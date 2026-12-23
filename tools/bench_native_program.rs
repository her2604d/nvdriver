//! Host-only test of actual native program preparation, with a mock VM.
#[path = "../kernel/native_program.rs"]
mod native_program;
use std::{hint::black_box, num::NonZeroU32, time::Instant};
mod small_vm {
    #[repr(usize)]
    #[derive(Clone, Copy, Debug)]
    pub enum Role {
        Code,
        Constants,
        Output,
        Qmd,
        Completion,
        Pushbuffer,
        Gpfifo,
    }
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Error {
        State,
        Injected,
    }
    pub struct SmallVm {
        pub bytes: Vec<u8>,
        pub writes: usize,
        pub write_bytes: usize,
        pub fail: usize,
    }
    impl SmallVm {
        pub fn new() -> Self {
            let mut b = vec![0xab; 7 * 4096];
            b[4 * 4096..4 * 4096 + 4].fill(0);
            Self {
                bytes: b,
                writes: 0,
                write_bytes: 0,
                fail: 0,
            }
        }
        pub fn gpu_va(&self, r: Role) -> Result<u64, Error> {
            Ok(0x20_0000 + r as u64 * 4096)
        }
        pub fn read_buffer(&mut self, r: Role, offset: u64, bytes: &mut [u8]) -> Result<(), Error> {
            let at = r as usize * 4096 + offset as usize;
            bytes.copy_from_slice(&self.bytes[at..at + bytes.len()]);
            Ok(())
        }
        #[inline(never)]
        pub fn write_buffer(&mut self, r: Role, offset: u64, bytes: &[u8]) -> Result<(), Error> {
            assert!(!matches!(r, Role::Completion));
            assert!(offset as usize + bytes.len() <= 4096);
            self.writes += 1;
            self.write_bytes += bytes.len();
            let at = r as usize * 4096 + offset as usize;
            let n = if self.fail == self.writes {
                bytes.len() / 2
            } else {
                bytes.len()
            };
            self.bytes[at..at + n].copy_from_slice(std::hint::black_box(&bytes[..n]));
            if self.fail == self.writes {
                Err(Error::Injected)
            } else {
                Ok(())
            }
        }
    }
}
use small_vm::SmallVm;
fn main() {
    let arg = std::env::args().nth(1).unwrap();
    if arg == "verify" {
        for subchannel in 0..=9 {
            for seed in [0, 1, 0xdead_beef, u32::MAX] {
                let mut vm = SmallVm::new();
                let out = native_program::populate(
                    &mut vm,
                    seed,
                    NonZeroU32::new(seed | 1).unwrap(),
                    subchannel,
                );
                println!("{subchannel}:{seed}:{out:?}:{:02x?}", vm.bytes);
                if out.is_ok() {
                    for failure in 1..=vm.writes {
                        let mut v = SmallVm::new();
                        v.fail = failure;
                        assert!(native_program::populate(
                            &mut v,
                            seed,
                            NonZeroU32::new(seed | 1).unwrap(),
                            subchannel
                        )
                        .is_err());
                        assert_eq!(v.writes, failure);
                    }
                }
            }
        }
        let mut vm = SmallVm::new();
        vm.bytes[4 * 4096] = 1;
        assert!(native_program::populate(&mut vm, 1, NonZeroU32::new(1).unwrap(), 0).is_err());
        assert_eq!(vm.writes, 0);
        return;
    }
    let subchannel: u8 = arg.parse().unwrap();
    let repeats = 16384;
    for sample in 0..12 {
        let mut elapsed = 0u128;
        let mut writes = 0;
        let mut bytes = 0;
        let mut vm = SmallVm::new();
        for i in 0..repeats {
            vm.writes = 0;
            vm.write_bytes = 0;
            let start = Instant::now();
            let out = native_program::populate(
                black_box(&mut vm),
                i as u32,
                NonZeroU32::new(7).unwrap(),
                subchannel,
            )
            .unwrap();
            elapsed += start.elapsed().as_nanos();
            black_box(out);
            black_box(&vm.bytes);
            writes = vm.writes;
            bytes = vm.write_bytes;
        }
        if sample > 0 {
            println!("{},{},{}", elapsed as f64 / repeats as f64, writes, bytes);
        }
    }
}
