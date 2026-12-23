# Composable hardware architecture: selector and dependency inventory (refs #1034)

Baseline: f1bb63dca29b2239c85f18f05fb9c300eed0ca55. This is an integration-boundary audit, not a complete hardware call graph or proof of compatibility.

| Existing authority | Reuse | Gap |
| --- | --- | --- |
| hardware.rs and hardware/generated.rs | Product/tuple admission and firmware capability | Admission does not establish implementation or physical support. |
| gpu/chip_arch.rs | BootId, ChipProfile, MmuFormat, primary classes | Family-level selector; unknown tuples and per-component compatibility need explicit evidence. |
| gpu/legacy_hal.rs | Separate Maxwell/Pascal chip-specific profiles | Retain legacy semantics; do not replace with generic class IDs. |
| mmu.rs and mmu/engine_discovery.rs | Page formats, capability and discovered engine descriptors | Format equality does not prove equal address width, supported pages or fault handling. |
| profile.rs / tools/driver_profile.py | Generated per-release firmware, ABI and engine/class data | Current global profile selection; mixed-device compatibility needs explicit verification, not an assumed per-device firmware switch. |
| gpu/class_list_gmc.rs / kernel/gsp_route.rs | GSP engine presence from FIFO and firmware caps | Reported presence is not implementation/qualification. Reuse instance-level presence source. |
| gpu/engine_set.rs / generated engine_set_tables.rs | Lifecycle lists and actual stage dispatcher | #1036 adds offline dependency checking; real edges and rollback must be evidenced before altering ordering. |
| kernel/gpu_arch.rs | Keyed architecture ownership | Construction currently specialized to GV100. |
| kernel/mmu_init.rs / kernel/shared_bar2.rs / kernel/fifo_reset.rs | Existing ownership, dependency and reset constraints | Do not replace concrete lifetimes or hardware sequencing with an unconstrained generic graph. |
| uvm/interface_abi.rs / kernel/modeset_ffi.rs / gpu/nvlink.rs | Existing exposed subsystem capabilities | Preserve ABI; do not report unqualified features to userspace. |

Integration order: model typed evidence and exact version contracts independently of hardware execution; derive descriptors from these authorities; validate a per-device manifest without new runtime dispatch; then migrate one audited component at a time. New dependency edges must be derived from source/verified behavior; never guess MMIO, firmware ABI, or sequencing.

Related work: #1035 interface metadata comparison, #1036 offline lifecycle qualification, #995 release profile and Blackwell boot work, #401 cross-generation performance qualification, #189 display enumeration. Keep contributions independent, reference the epic, and recheck overlap as upstream evolves.

Unresolved: exhaustive per-engine dependencies, actual per-device firmware compatibility, full qualification and real hardware measurements. This inventory identifies boundaries and remaining evidence requirements; it does not close them.
