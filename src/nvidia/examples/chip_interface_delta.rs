//! Offline comparison of existing chip-profile metadata; not a hardware probe.
use nv_rs_core::{
    gpu::chip_arch::{profile_for, ChipProfile},
    hardware::CHIPS,
};
use std::{env, process::ExitCode};

fn known_profile(arg: &str) -> Result<ChipProfile, String> {
    let (arch, imp) = arg
        .split_once(':')
        .ok_or("expected hexadecimal ARCH:IMPL")?;
    let parse = |s: &str| u32::from_str_radix(s, 16).map_err(|_| "invalid hexadecimal field");
    let (arch, imp) = (parse(arch)?, parse(imp)?);
    if arch > 0x3f || imp > 0xf {
        return Err("architecture or implementation out of range".into());
    }
    if !CHIPS
        .iter()
        .any(|c| c.soc == 0 && c.architecture == arch && c.implementation == imp)
    {
        return Err(format!(
            "unknown discrete tuple {arch:02x}:{imp:x} in baseline CHIPS; review required"
        ));
    }
    profile_for(arch, imp).ok_or_else(|| "known tuple has no profile; review required".into())
}

#[derive(Debug, PartialEq, Eq)]
struct Row {
    interface: &'static str,
    old: String,
    new: String,
}

fn delta(a: ChipProfile, b: ChipProfile) -> Vec<Row> {
    macro_rules! row {
        ($field:ident) => {
            Row {
                interface: stringify!($field),
                old: format!("{:?}", a.$field),
                new: format!("{:?}", b.$field),
            }
        };
    }
    vec![
        row!(mmu_format),
        row!(compute_class),
        row!(three_d_class),
        row!(channel_class),
        row!(copy_engine_class),
        row!(usermode_class),
        row!(gsp_firmware),
        row!(gsp_supported),
        row!(gsp_default),
    ]
}

fn run(args: &[String]) -> Result<(), String> {
    if args.len() != 2 {
        return Err(
            "usage: cargo run -p nv-rs-core --example chip_interface_delta -- ARCH:IMPL ARCH:IMPL"
                .into(),
        );
    }
    let a = known_profile(&args[0])?;
    let b = known_profile(&args[1])?;
    println!(
        "{:?} {:02x}:{:x} -> {:?} {:02x}:{:x}",
        a.family, a.boot42_arch, a.boot42_impl, b.family, b.boot42_arch, b.boot42_impl
    );
    println!("Static baseline metadata only; matching values are NOT compatibility or physical qualification.");
    for row in delta(a, b) {
        let status = if row.old == row.new {
            "same metadata"
        } else {
            "changed: review"
        };
        println!("{}: {} -> {} ({})", row.interface, row.old, row.new, status);
    }
    println!("Unmodeled interfaces, board/fuse topology, firmware ABI and lifecycle dependencies: review required.");
    Ok(())
}

fn main() -> ExitCode {
    match run(&env::args().skip(1).collect::<Vec<_>>()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("{err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unchanged_profile_has_no_metadata_delta() {
        let p = known_profile("14:0").unwrap();
        assert!(delta(p, p).iter().all(|r| r.old == r.new));
    }

    #[test]
    fn ampere_to_ada_reuses_metadata_not_all_interfaces() {
        let rows = delta(
            known_profile("17:2").unwrap(),
            known_profile("19:2").unwrap(),
        );
        for name in [
            "mmu_format",
            "channel_class",
            "copy_engine_class",
            "usermode_class",
        ] {
            let r = rows.iter().find(|r| r.interface == name).unwrap();
            assert_eq!(r.old, r.new);
        }
        for name in ["compute_class", "three_d_class"] {
            let r = rows.iter().find(|r| r.interface == name).unwrap();
            assert_ne!(r.old, r.new);
        }
    }

    #[test]
    fn rejects_unknown_and_malformed_tuples() {
        for arg in ["3f:0", "14:ff", "40:0", "foo", "14:0:1", "14:zz"] {
            assert!(known_profile(arg).is_err(), "{arg}");
        }
    }

    #[test]
    fn every_known_discrete_profile_reports_all_nine_fields() {
        for c in CHIPS.iter().filter(|c| c.soc == 0 && c.architecture != 0) {
            let p = known_profile(&format!("{:x}:{:x}", c.architecture, c.implementation)).unwrap();
            assert_eq!(delta(p, p).len(), 9);
        }
    }
}
