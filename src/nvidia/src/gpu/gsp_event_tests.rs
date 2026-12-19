//! The RPC tables extracted from the releases (`tools/gsp_rpc_profile.py`) against what nvidia_rs has typed in by hand
//! (`gsp_rpc::{func, event}`, `gsp_rpc_codec`'s descriptors).

use super::base::BASE;
use super::*;
use crate::gpu::{gsp_rpc, gsp_rpc_codec};
use crate::profile::v620_85_02::PROFILE as P620;

#[test]
fn base_is_580_178_04_and_every_profile_carries_its_release() {
    assert_eq!(BASE.release, "580.178.04");
    for p in crate::profile::PROFILES {
        assert_eq!(p.rpc.release, p.version);
    }
}

#[test]
fn lookups_by_name_and_number() {
    // 580.178.04 gives 0x1023 to NVLINK_ABM_FABRIC_HEALTH_MASK_UPDATE; 615.71.09 and later to TRIGGER_BUGCHECK and
    // move the NVLink one to 0x102d (rpc_global_enums.h of each release)
    assert_eq!(
        BASE.event_name(0x1023),
        Some("NVLINK_ABM_FABRIC_HEALTH_MASK_UPDATE")
    );
    assert_eq!(BASE.event("TRIGGER_BUGCHECK"), None);
    for p in crate::profile::PROFILES {
        assert_eq!(
            p.rpc.event("TRIGGER_BUGCHECK"),
            Some(0x1023),
            "{}",
            p.version
        );
        assert_eq!(
            p.rpc.event("NVLINK_ABM_FABRIC_HEALTH_MASK_UPDATE"),
            Some(0x102d),
            "{}",
            p.version
        );
    }
    assert_eq!(BASE.function("FREE"), Some(10));
    assert!(BASE.layout("rpc_rc_triggered_v17_02").is_some());
    // the newest version of a request nvidia_rs encodes (ECC_NOTIFIER_WRITE_ACK has no payload structure)
    assert!(BASE.request("rpc_set_guest_system_info").is_some());
    assert!(name_eq("RC_TRIGGERED", "RC_TRIGGERED") && !name_eq("RC_TRIGGERED", "RC_TRIGGERE"));
}

/// `gsp_rpc_codec`'s descriptors are typed in: each one not flagged `r620_addition` must carry 580.178.04's number for
/// its name, each flagged one 620.85.02's, and a flagged one must be new in the 6xx releases.
#[test]
fn codec_descriptors_match_the_extracted_numbering() {
    for d in gsp_rpc_codec::EVENT_DESCRIPTORS
        .iter()
        .filter(|d| !d.sentinel)
    {
        let (abi, what) = if d.r620_addition {
            (P620.rpc, "620.85.02")
        } else {
            (&BASE, "580.178.04")
        };
        assert_eq!(abi.event(d.name), Some(d.id), "event {} in {what}", d.name);
        if d.r620_addition && BASE.event(d.name).is_some() {
            // known in 580.178.04 under another number: renumbered, not added
            assert_ne!(BASE.event(d.name), Some(d.id), "event {}", d.name);
        }
    }
    for d in gsp_rpc_codec::RPC_DESCRIPTORS {
        if d.name.starts_with("NUM_") {
            continue;
        }
        let (abi, what) = if d.r620_addition {
            (P620.rpc, "620.85.02")
        } else {
            (&BASE, "580.178.04")
        };
        assert_eq!(
            abi.function(d.name),
            Some(d.id),
            "function {} in {what}",
            d.name
        );
    }
}

/// `gsp_rpc::event` and `gsp_rpc_codec::event` are two typed-in copies of the same numbers: they must agree.
#[test]
fn gsp_rpc_event_numbers_agree_with_the_codec() {
    use gsp_rpc::event as a;
    use gsp_rpc_codec::event as b;
    for (x, y) in [
        (a::GSP_INIT_DONE, b::GSP_INIT_DONE),
        (a::GSP_RUN_CPU_SEQUENCER, b::GSP_RUN_CPU_SEQUENCER),
        (a::POST_EVENT, b::POST_EVENT),
        (a::RC_TRIGGERED, b::RC_TRIGGERED),
        (a::MMU_FAULT_QUEUED, b::MMU_FAULT_QUEUED),
        (a::OS_ERROR_LOG, b::OS_ERROR_LOG),
        (a::UCODE_LIBOS_PRINT, b::UCODE_LIBOS_PRINT),
        (a::GSP_LOCKDOWN_NOTICE, b::GSP_LOCKDOWN_NOTICE),
        (a::GSP_POST_NOCAT_RECORD, b::GSP_POST_NOCAT_RECORD),
        (a::FECS_ERROR, b::FECS_ERROR),
        (a::RECOVERY_ACTION, b::RECOVERY_ACTION),
        (a::TRIGGER_BUGCHECK, b::TRIGGER_BUGCHECK),
        (a::BIND_BAR2, b::BIND_BAR2),
        (a::FORCED_DRIVER_SHUTDOWN, b::FORCED_DRIVER_SHUTDOWN),
        (a::PMU_HALTED, b::PMU_HALTED),
        (
            a::NVLINK_ABM_FABRIC_HEALTH_MASK_UPDATE,
            b::NVLINK_ABM_FABRIC_HEALTH_MASK_UPDATE,
        ),
    ] {
        assert_eq!(x, y);
    }
}
