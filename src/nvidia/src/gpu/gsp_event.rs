//! The GSP-RM RPC interface per release (`tools/gsp_rpc_profile.py`).
//!
//! Function and event numbers, the set of events stock kernel RM dispatches from `_kgspProcessRpcEvent`
//! (`kernel_gsp.c`), and the C layout of every structure a handler reads differ between releases under the same
//! names: 580.178.04 numbers `NVLINK_ABM_FABRIC_HEALTH_MASK_UPDATE` 0x1023, 615.71.09 and later give 0x1023 to
//! `TRIGGER_BUGCHECK`; `rpc_rc_triggered_v17_02` grew `rcChannelInfoType`/`instblk*` in 615.71.09 and
//! `bHangDebugDumpStaged` in 620.85.02. None of that is written here: [`RpcAbi`] is extracted from the release's
//! sources (580.178.04: [`base::BASE`]; a driver profile: its `rpc`), and callers look numbers, dispatch and layouts
//! up by their stock names (AGENTS.md section 1).

#[path = "gsp_event_base.rs"]
pub mod base;

/// One member of a C structure (`offset`/`size` in bytes; `count` 0 for a flexible array).
pub struct Field {
    pub name: &'static str,
    pub offset: u32,
    pub size: u32,
    pub count: u32,
}

/// A C structure of the release (`sizeof` is `bytes`).
pub struct Struct {
    pub name: &'static str,
    pub bytes: u32,
    pub fields: &'static [Field],
}

/// One `case` of `_kgspProcessRpcEvent`: the event, the handler it calls and the structure the handler reads
/// (`""`: none; `handler` `""`: listed without a handler, e.g. `GSP_INIT_DONE` handled by `_kgspRpcRecvPoll`).
pub struct Dispatch {
    pub event: u32,
    pub name: &'static str,
    pub handler: &'static str,
    pub structure: &'static str,
}

/// The GSP-RM RPC interface of one release (`tools/gsp_rpc_profile.py`).
pub struct RpcAbi {
    pub release: &'static str,
    pub num_functions: u32,
    pub num_events: u32,
    /// `NV_VGPU_MSG_FUNCTION_*` (name without the prefix, number).
    pub functions: &'static [(&'static str, u32)],
    /// `NV_VGPU_MSG_EVENT_*`.
    pub events: &'static [(&'static str, u32)],
    pub dispatch: &'static [Dispatch],
    /// The events `_kgspProcessRpcEvent` processes while polling at boot without the API lock.
    pub bootup_unlocked: &'static [u32],
    /// `OS_BUG_CHECK_BUGCODE_STR`: the text `osBugCheck` panics with, by bug code (`TRIGGER_BUGCHECK`).
    pub bugcodes: &'static [&'static str],
    /// `GPU_RECOVERY_EVENT_TYPE` (name without the prefix, value): numbered per release.
    pub recovery_types: &'static [(&'static str, u32)],
    /// What `kgspInitRm` sends once GSP-RM answers.
    pub boot: Boot,
    pub layouts: &'static [Struct],
}

/// What `kgspInitRm` sends once GSP-RM answers, with its default values (`tools/gsp_rpc_profile.py`).
pub struct Boot {
    /// `NV_RM_RPC_SET_GUEST_SYSTEM_INFO` before `GET_GSP_STATIC_INFO` (580.178.04 on every GSP client; 615.71.09
    /// and later from the vGPU guest paths only).
    pub guest_system_info: bool,
    /// `VGX_MAJOR_VERSION_NUMBER`, `VGX_MINOR_VERSION_NUMBER` (`vgpu_version.h`).
    pub vgx_version: (u32, u32),
    /// `INIT_GSP_TRACE_CRASH_BUFFER`: records per RATS buffer (`RmGspTraceCrashLoggingBufferSize` default); 0 when
    /// the release does not send it.
    pub trace_records: u32,
    /// `sizeof` one RATS record.
    pub trace_record_bytes: u32,
}

/// `a == b` for names, through [`crate::le::idx::eq`]. Comparing names with `==` (or matching on string literals)
/// makes LLVM call `memcmp`, and in the kernel object that libcall goes through the GOT (the precompiled `core` asks
/// for it), a relocation the x86 module loader does not take (`tools/check_kernel_module.py`:
/// `no_unsupported_GOT_relocations`).
pub fn name_eq(a: &str, b: &str) -> bool {
    crate::le::idx::eq(a.as_bytes(), b.as_bytes())
}

/// `name` is `prefix` followed by `_v` and more ([`RpcAbi::request`]), compared as [`name_eq`] does.
fn versioned_of(name: &str, prefix: &str) -> bool {
    name.len() > prefix.len() + 2
        && name.is_char_boundary(prefix.len())
        && name_eq(&name[..prefix.len()], prefix)
        && name_eq(&name[prefix.len()..prefix.len() + 2], "_v")
}

impl Struct {
    pub fn field(&self, name: &str) -> Option<&'static Field> {
        self.fields.iter().find(|f| name_eq(f.name, name))
    }
}

impl RpcAbi {
    pub fn function(&self, name: &str) -> Option<u32> {
        self.functions
            .iter()
            .find(|f| name_eq(f.0, name))
            .map(|f| f.1)
    }

    pub fn event(&self, name: &str) -> Option<u32> {
        self.events.iter().find(|e| name_eq(e.0, name)).map(|e| e.1)
    }

    /// The event's name (`NV_VGPU_MSG_EVENT_<name>`) in this release.
    pub fn event_name(&self, id: u32) -> Option<&'static str> {
        self.events.iter().find(|e| e.1 == id).map(|e| e.0)
    }

    /// The `_kgspProcessRpcEvent` case of event `id`; `None`: stock logs it as unexpected and ignores it.
    pub fn dispatched(&self, id: u32) -> Option<&'static Dispatch> {
        self.dispatch.iter().find(|d| d.event == id)
    }

    pub fn layout(&self, name: &str) -> Option<&'static Struct> {
        self.layouts.iter().find(|s| name_eq(s.name, name))
    }

    /// The request structure `rpc_<prefix>_v*` of this release.
    pub fn request(&self, prefix: &str) -> Option<&'static Struct> {
        // the extraction keeps one version per request structure (the newest the release defines)
        self.layouts.iter().find(|s| versioned_of(s.name, prefix))
    }

    /// The `GPU_RECOVERY_EVENT_TYPE` member `value` names in this release.
    pub fn recovery_type(&self, value: u32) -> Option<&'static str> {
        self.recovery_types
            .iter()
            .find(|r| r.1 == value)
            .map(|r| r.0)
    }

    /// `osBugCheck`: a code past the table is `OS_BUG_CHECK_BUGCODE_UNKNOWN` (0).
    pub fn bugcode(&self, code: u32) -> &'static str {
        let i = if (code as usize) < self.bugcodes.len() {
            code as usize
        } else {
            0
        };
        self.bugcodes.get(i).copied().unwrap_or("Unknown Error")
    }

    pub fn is_bootup_unlocked(&self, id: u32) -> bool {
        self.bootup_unlocked.contains(&id)
    }
}

/// The RPC interface in effect: the active driver profile's, else 580.178.04's.
pub fn active() -> &'static RpcAbi {
    match crate::profile::active() {
        Some(p) => p.rpc,
        None => &base::BASE,
    }
}

#[cfg(test)]
#[path = "gsp_event_tests.rs"]
mod tests;
