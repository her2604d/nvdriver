//! Host-only arena construction benchmark using actual Tree and a mock adapter.
use nv_rs_core::dma::BackendError;
use nv_rs_core::mmu::{
    arena_tables::{AllocationFailure, CpuPage, EditSlot, NewSlot, NodeSlot, Pool, Tree},
    Architecture,
};
use std::{cell::RefCell, hint::black_box, rc::Rc, time::Instant};

#[derive(Default)]
struct Seen {
    pages: Vec<Option<Box<[u8; 4096]>>>,
    writes: usize,
    bytes: usize,
}
struct Memory(Rc<RefCell<Seen>>);
impl Pool for Memory {
    type Page = usize;
    fn allocate(&mut self) -> Result<usize, AllocationFailure<usize>> {
        let mut s = self.0.borrow_mut();
        let i = s.pages.len();
        s.pages.push(Some(Box::new([0xab; 4096])));
        Ok(i)
    }
    fn release(&mut self, p: &mut usize) -> Result<(), BackendError> {
        assert!(self.0.borrow_mut().pages[*p].take().is_some());
        Ok(())
    }
    fn address(&self, p: &usize) -> Result<u64, BackendError> {
        Ok(0x100000 + (*p as u64) * 4096)
    }
    fn read(&mut self, p: CpuPage<'_, usize>, o: u64, b: &mut [u8]) -> Result<(), BackendError> {
        b.copy_from_slice(
            &self.0.borrow().pages[*p.page()].as_ref().unwrap()[o as usize..o as usize + b.len()],
        );
        Ok(())
    }
    #[inline(never)]
    fn write(&mut self, p: CpuPage<'_, usize>, o: u64, b: &[u8]) -> Result<(), BackendError> {
        let mut s = self.0.borrow_mut();
        s.writes += 1;
        s.bytes += b.len();
        s.pages[*p.page()].as_mut().unwrap()[o as usize..o as usize + b.len()]
            .copy_from_slice(black_box(b));
        Ok(())
    }
    fn flush(&mut self, _: CpuPage<'_, usize>) -> Result<(), BackendError> {
        Ok(())
    }
}
fn main() {
    let n: usize = std::env::args().nth(1).unwrap().parse().unwrap();
    let repeats = if n < 16 { 128 } else { 16 };
    for sample in 0..12 {
        let mut total = 0u128;
        let mut writes = 0usize;
        let mut bytes = 0usize;
        let mut tables = 0usize;
        for _ in 0..repeats {
            let seen = Rc::new(RefCell::new(Seen::default()));
            let mut nodes: Vec<_> = (0..n + 16).map(|_| NodeSlot::empty()).collect();
            let mut edits = [const { EditSlot::empty() }; 5];
            let mut new = [const { NewSlot::empty() }; 5];
            let mut tree = match Tree::new(
                Memory(seen.clone()),
                &mut nodes,
                &mut edits,
                &mut new,
                Architecture::Volta,
                false,
            ) {
                Ok(t) => t,
                Err(_) => panic!("new"),
            };
            let start = Instant::now();
            tree.initialize().unwrap();
            for i in 0..n {
                tree.sparsify_4k((i as u64) * 0x200000).unwrap();
            }
            total += start.elapsed().as_nanos();
            tables = tree.table_count();
            assert_eq!(tree.inspect_4k((n as u64 - 1) * 0x200000).unwrap()[4], 8);
            let s = seen.borrow();
            writes = s.writes;
            bytes = s.bytes;
            drop(s);
            tree.drain().unwrap();
            assert!(seen.borrow().pages.iter().all(Option::is_none));
        }
        if sample > 0 {
            println!(
                "{},{},{},{}",
                total as f64 / repeats as f64,
                writes,
                bytes,
                tables
            );
        }
    }
}
