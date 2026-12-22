extern crate std;
use super::pageable::*;
use std::vec::Vec;

const OWNER: u64 = 0x1000_0000;
const OTHER_OWNER: u64 = 0x2000_0000;
const TOKEN: u64 = 0x40;
const OTHER_TOKEN: u64 = 0x50;
const PAGE: u64 = 0x1234_5000;

fn mapping(owner: u64, va: u64, dma: u64, notifier: u64, writable: bool) -> PageableMapping {
    PageableMapping {
        owner,
        gpu_id: 0,
        va,
        dma,
        page: PAGE,
        notifier,
        tree: 0,
        writable,
    }
}

#[test]
fn fault_decision_matrix() {
    let read_only = mapping(OWNER, 0x1_0000, 0xaaaa, TOKEN, false);
    let writable = mapping(OWNER, 0x1_0000, 0xbbbb, TOKEN, true);
    assert_eq!(
        decide_fault(None, false),
        FaultDecision::Populate { write: false }
    );
    assert_eq!(
        decide_fault(None, true),
        FaultDecision::Populate { write: true }
    );
    assert_eq!(
        decide_fault(Some(&read_only), false),
        FaultDecision::AlreadyMapped { dma: 0xaaaa }
    );
    assert_eq!(
        decide_fault(Some(&read_only), true),
        FaultDecision::Populate { write: true }
    );
    assert_eq!(
        decide_fault(Some(&writable), false),
        FaultDecision::AlreadyMapped { dma: 0xbbbb }
    );
    assert_eq!(
        decide_fault(Some(&writable), true),
        FaultDecision::AlreadyMapped { dma: 0xbbbb }
    );
}

#[test]
fn table_insert_find_and_replace() {
    let mut table: PageableTable<2> = PageableTable::new();
    assert!(table.is_empty());
    assert_eq!(
        table.insert(mapping(OWNER, 0x1000, 0x11, TOKEN, false)),
        Ok(None)
    );
    assert_eq!(table.len(), 1);
    assert_eq!(table.find(OWNER, 0, 0x1000).unwrap().dma, 0x11);
    assert!(table.find(OWNER, 1, 0x1000).is_none());
    assert!(table.find(OTHER_OWNER, 0, 0x1000).is_none());
    let old = table
        .insert(mapping(OWNER, 0x1000, 0x22, TOKEN, true))
        .unwrap()
        .unwrap();
    assert_eq!(old.dma, 0x11);
    assert_eq!(table.len(), 1);
    assert!(table.find(OWNER, 0, 0x1000).unwrap().writable);
    assert_eq!(
        table.insert(mapping(OWNER, 0x2000, 0x33, TOKEN, false)),
        Ok(None)
    );
    assert_eq!(
        table.insert(mapping(OWNER, 0x3000, 0x44, TOKEN, false)),
        Err(PageableTableFull)
    );
    assert_eq!(table.len(), 2);
    let found = table.find_mut(OWNER, 0, 0x2000).unwrap();
    found.writable = true;
    assert!(table.find(OWNER, 0, 0x2000).unwrap().writable);
    assert_eq!(table.remove(OWNER, 0, 0x2000).unwrap().dma, 0x33);
    assert!(table.remove(OWNER, 0, 0x2000).is_none());
    assert_eq!(table.len(), 1);
}

#[test]
fn invalidation_drops_only_the_notifier_and_inclusive_range() {
    let mut table: PageableTable<8> = PageableTable::new();
    for (va, notifier) in [
        (0x1000, TOKEN),
        (0x2000, TOKEN),
        (0x3000, TOKEN),
        (0x4000, OTHER_TOKEN),
        (0x5000, OTHER_TOKEN),
    ] {
        table
            .insert(mapping(OWNER, va, va, notifier, false))
            .unwrap();
    }
    let mut dropped = Vec::new();
    let mut seen = Vec::new();
    let count = table.invalidate_notifier(TOKEN, 0x1000, 0x2000, 7, &mut |m, reason| {
        seen.push((m.va, m.notifier));
        dropped.push((m.va, reason));
    });
    assert_eq!(count, 2);
    assert_eq!(seen, [(0x1000, TOKEN), (0x2000, TOKEN)]);
    assert_eq!(
        dropped,
        [
            (0x1000, UnmapReason::CpuInvalidation { seq: 7 }),
            (0x2000, UnmapReason::CpuInvalidation { seq: 7 }),
        ]
    );
    // Adjacent page of the same notifier and another notifier's page stay.
    assert!(table.find(OWNER, 0, 0x1000).is_none());
    assert!(table.find(OWNER, 0, 0x2000).is_none());
    assert!(table.find(OWNER, 0, 0x3000).is_some());
    assert!(table.find(OWNER, 0, 0x4000).is_some());
    assert!(table.find(OWNER, 0, 0x5000).is_some());
    // Other owner's page with the same VA/notifier is untouched.
    table
        .insert(mapping(OTHER_OWNER, 0x1000, 0x99, TOKEN, false))
        .unwrap();
    let mut n = 0;
    table.invalidate_notifier(TOKEN, 0x1000, 0x1000, 8, &mut |_, _| n += 1);
    assert_eq!(n, 1);
    assert!(table.find(OWNER, 0, 0x3000).is_some());
    assert!(table.find(OTHER_OWNER, 0, 0x1000).is_none());
}

#[test]
fn owner_teardown_removes_all_of_its_pages() {
    let mut table: PageableTable<8> = PageableTable::new();
    table
        .insert(mapping(OWNER, 0x1000, 1, TOKEN, false))
        .unwrap();
    table
        .insert(mapping(OWNER, 0x2000, 2, OTHER_TOKEN, true))
        .unwrap();
    table
        .insert(mapping(OTHER_OWNER, 0x1000, 3, TOKEN, false))
        .unwrap();
    let mut count = 0;
    table.remove_owner(OWNER, &mut |m, reason| {
        assert_eq!(reason, UnmapReason::VaSpaceDestroyed);
        assert_eq!(m.owner, OWNER);
        count += 1;
    });
    assert_eq!(count, 2);
    assert_eq!(table.len(), 1);
    assert!(table.find(OTHER_OWNER, 0, 0x1000).is_some());
}

#[test]
fn overlap_and_page_range_boundaries() {
    assert!(ranges_overlap(0x1000, 0x2000, 0x1ffc, 0x3000));
    assert!(!ranges_overlap(0x1000, 0x2000, 0x2000, 0x3000));
    assert!(!ranges_overlap(0x2000, 0x3000, 0x1000, 0x2000));
    assert!(invalidated_by(0x1000, 0x1000, 0x1000));
    assert!(invalidated_by(0x1fff, 0x1000, 0x1fff));
    assert!(!invalidated_by(0x0fff, 0x1000, 0x1fff));
    assert!(!invalidated_by(0x2000, 0x1000, 0x1fff));
    assert_eq!(page_range(0x1_0000, 3), Some((0x1_0000, 0x1_3000)));
    assert_eq!(page_range(0x1_0010, 1), None);
    assert_eq!(page_range(0x1_0000, 0), None);
    assert_eq!(page_range(!0xfff, 1), None);
}
