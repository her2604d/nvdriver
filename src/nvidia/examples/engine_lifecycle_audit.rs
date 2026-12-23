//! Offline lifecycle-plan qualification for prospective engine integrations.
//! Uses the production EngineSet planner; never executes hardware callbacks.
use nv_rs_core::gpu::engine_set::{
    Construction, EngineSet, EngineState, List, Order, CLASSES, ORDER,
};
use std::{collections::BTreeMap, process::ExitCode};

/// An explicit instance-level resource dependency, not inferred from order.
#[derive(Debug, Clone, Copy)]
struct Dependency {
    consumer: u32,
    provider: u32,
}

#[derive(Debug, PartialEq, Eq)]
enum Fault {
    Duplicate(List, u32),
    DifferentMembership(List),
    Unavailable(u32),
    WrongOrder(List, u32, u32),
}

/// Check the four real planner outputs before any lifecycle callbacks execute.
/// A cycle necessarily violates at least one strict precedence constraint.
fn audit(plan: &EngineSet, dependencies: &[Dependency]) -> Result<(), Fault> {
    let mut baseline = BTreeMap::new();
    for list in List::ALL {
        let mut positions = BTreeMap::new();
        for (index, &descriptor) in plan.list(list).iter().enumerate() {
            if positions.insert(descriptor, index).is_some() {
                return Err(Fault::Duplicate(list, descriptor));
            }
        }
        if list == List::Init {
            baseline = positions.clone();
        } else if !positions.keys().eq(baseline.keys()) {
            return Err(Fault::DifferentMembership(list));
        }
        for edge in dependencies {
            // An absent or omitted provider must not satisfy a dependency.
            let active = |id| plan.state(id) == Some(EngineState::Constructed);
            if !active(edge.consumer) {
                return Err(Fault::Unavailable(edge.consumer));
            }
            if !active(edge.provider) {
                return Err(Fault::Unavailable(edge.provider));
            }
            let consumer = positions
                .get(&edge.consumer)
                .ok_or(Fault::Unavailable(edge.consumer))?;
            let provider = positions
                .get(&edge.provider)
                .ok_or(Fault::Unavailable(edge.provider))?;
            let forward = matches!(list, List::Init | List::Load);
            if (forward && provider >= consumer) || (!forward && consumer >= provider) {
                return Err(Fault::WrongOrder(list, edge.consumer, edge.provider));
            }
        }
    }
    Ok(())
}

// Synthetic class chosen outside the baseline class table. Never a hardware ID.
const SYNTHETIC: u32 = 0x00ff_ffff;
fn extended_plan() -> Result<(EngineSet, Dependency), String> {
    if CLASSES.iter().any(|c| c.class_id == SYNTHETIC)
        || ORDER.iter().any(|o| o.class_id == SYNTHETIC)
    {
        return Err("synthetic class collides with baseline".into());
    }
    let baseline = EngineSet::gv100(|_| Construction::Constructed).map_err(|e| format!("{e:?}"))?;
    let provider = *baseline.list(List::Init).last().ok_or("empty baseline")?;
    let mut order = ORDER.to_vec();
    order.push(Order {
        class_id: SYNTHETIC,
        flags: 0xf,
    });
    let plan = EngineSet::build(
        &order,
        |class| {
            if class == SYNTHETIC {
                1
            } else {
                CLASSES
                    .iter()
                    .find(|c| c.class_id == class)
                    .map_or(0, |c| c.gv100_instances)
            }
        },
        |_| Construction::Constructed,
    )
    .map_err(|e| format!("{e:?}"))?;
    Ok((
        plan,
        Dependency {
            consumer: SYNTHETIC << 8,
            provider,
        },
    ))
}

fn run() -> Result<(), String> {
    let baseline = EngineSet::gv100(|_| Construction::Constructed).map_err(|e| format!("{e:?}"))?;
    audit(&baseline, &[]).map_err(|e| format!("baseline: {e:?}"))?;
    let (extended, edge) = extended_plan()?;
    audit(&extended, &[edge]).map_err(|e| format!("extension: {e:?}"))?;
    for list in List::ALL {
        let retained: Vec<_> = extended
            .list(list)
            .iter()
            .copied()
            .filter(|id| *id != edge.consumer)
            .collect();
        if retained != baseline.list(list) {
            return Err(format!("extension changed baseline order: {list:?}"));
        }
    }
    println!(
        "Baseline GV100: {} descriptors; unique and identical membership across all four lists",
        baseline.count()
    );
    println!("Synthetic extension: {} descriptors; explicit dependency order validated in all four lists; baseline order unchanged", extended.count());
    println!("Construction is simulated. Real hardware dependencies, callbacks and qualification are not established by this audit.");
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nv_rs_core::gpu::engine_set::Absence;

    fn plan(order: &[Order]) -> EngineSet {
        EngineSet::build(order, |_| 1, |_| Construction::Constructed).unwrap()
    }
    fn entry(class_id: u32, flags: u8) -> Order {
        Order { class_id, flags }
    }
    fn edge(consumer: u32, provider: u32) -> Dependency {
        Dependency {
            consumer: consumer << 8,
            provider: provider << 8,
        }
    }

    #[test]
    fn existing_and_extended_planner_pass() {
        run().unwrap();
    }

    #[test]
    fn equal_counts_do_not_prove_equal_membership() {
        let p = plan(&[entry(1, 1), entry(2, 14)]);
        assert_eq!(audit(&p, &[]), Err(Fault::DifferentMembership(List::Load)));
    }

    #[test]
    fn duplicate_descriptor_rejected() {
        let p = plan(&[entry(1, 15), entry(1, 15)]);
        assert_eq!(audit(&p, &[]), Err(Fault::Duplicate(List::Init, 1 << 8)));
    }

    #[test]
    fn checks_forward_and_reverse_dependency_order() {
        let p = plan(&[entry(1, 15), entry(2, 15)]);
        assert_eq!(audit(&p, &[edge(2, 1)]), Ok(()));
        assert_eq!(
            audit(&p, &[edge(1, 2)]),
            Err(Fault::WrongOrder(List::Init, 256, 512))
        );
        // Same membership, but unload order is deliberately wrong.
        let p = plan(&[entry(1, 11), entry(2, 15), entry(1, 4)]);
        assert_eq!(
            audit(&p, &[edge(2, 1)]),
            Err(Fault::WrongOrder(List::Unload, 512, 256))
        );
    }

    #[test]
    fn cycles_and_self_dependencies_rejected() {
        let p = plan(&[entry(1, 15), entry(2, 15)]);
        assert!(audit(&p, &[edge(2, 1), edge(1, 2)]).is_err());
        assert!(audit(&p, &[edge(1, 1)]).is_err());
    }

    #[test]
    fn missing_or_omitted_provider_rejected() {
        let mut p = plan(&[entry(1, 15), entry(2, 15)]);
        assert_eq!(audit(&p, &[edge(2, 3)]), Err(Fault::Unavailable(768)));
        assert!(p.destroy(256, Absence::Omitted));
        assert_eq!(audit(&p, &[edge(2, 1)]), Err(Fault::Unavailable(256)));
    }
}
