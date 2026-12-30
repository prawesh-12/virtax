//! Catching a processor at a function, for a tool that looks at real calls of it: the processor stops before the
//! first instruction, and every other one with it, until the tool lets them go on. The machine's phase stays Running,
//! so that whatever watches the machine does not take it for a paused one.
//!
//! The function's first byte in the machine's memory becomes a breakpoint, so every program that has the page is
//! caught, at whatever address: each new process has a library at another one. When the instruction there does nothing
//! for the original function, `endbr64` or the door in its place, it is passed over as the processor goes on. Any
//! other is put back for a moment and run alone: another processor may come by uncaught then.

use kvm_ioctls::VcpuFd;
use vm_memory::GuestAddress;

/// Where processors are caught, in the machine's memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Trap {
    pub page: u64,
    pub offset: u32,
    /// The byte that the breakpoint took the place of.
    pub was: u8,
    /// Whether the first instruction does nothing.
    pub passed_over: bool,
}

impl Trap {
    pub fn at(&self) -> GuestAddress {
        GuestAddress(self.page * 4096 + u64::from(self.offset))
    }
}

/// `int3`
pub const BREAKPOINT: u8 = 0xcc;
/// How many bytes `endbr64` and a door have.
const PASSED_OVER: u64 = 4;

/// Whether these four bytes are `endbr64`, or a door: a short jump and two bytes that are never reached.
pub fn does_nothing(first: [u8; 4]) -> bool {
    matches!(first, [0xf3, 0x0f, 0x1e, 0xfa] | [0xeb, _, 0xcc, 0xcc])
}

/// Bytes of the machine's memory to change, for a page it has a copy of its own of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub at: u64,
    pub old: Vec<u8>,
    pub new: Vec<u8>,
}

/// Where a processor was when it was asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    pub address: u64,
    /// The memory page the address leads to, when it leads to one.
    pub page: Option<u64>,
    /// Whether it ran a program, not the machine's kernel.
    pub user: bool,
}

/// What one processor's thread keeps of its trap.
#[derive(Debug, Default)]
pub struct Watch {
    armed: bool,
    /// It was caught, and goes on with the function's first instruction.
    over: bool,
    /// It runs that instruction alone, with the breakpoint away.
    stepping: bool,
    /// The breakpoint it came to is the machine's own, which gets to hear of it.
    inject: bool,
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use kvm_bindings::{
        KVM_GUESTDBG_BLOCKIRQ, KVM_GUESTDBG_ENABLE, KVM_GUESTDBG_INJECT_BP,
        KVM_GUESTDBG_SINGLESTEP, KVM_GUESTDBG_USE_SW_BP, kvm_guest_debug,
    };

    use vm_memory::{Bytes as _, GuestMemoryBackend};

    use super::*;

    impl Watch {
        /// Brings the processor to where it goes on, and its debug state to `trap`; called before each run.
        pub fn ready(
            &mut self,
            vcpu: &VcpuFd,
            guest: &impl GuestMemoryBackend,
            trap: Option<Trap>,
        ) -> Result<(), kvm_ioctls::Error> {
            let over = std::mem::take(&mut self.over);
            match trap {
                Some(trap) if over && !trap.passed_over => {
                    put(guest, trap, trap.was)?;
                    vcpu.set_guest_debug(&kvm_guest_debug {
                        control: KVM_GUESTDBG_ENABLE | KVM_GUESTDBG_SINGLESTEP | KVM_GUESTDBG_BLOCKIRQ,
                        ..Default::default()
                    })?;
                    self.stepping = true;
                    self.armed = false;
                    return Ok(());
                }
                Some(trap) if over => {
                    let mut regs = vcpu.get_regs()?;
                    regs.rip += PASSED_OVER;
                    // What was caught may stand elsewhere by now only if somebody else moved it: never here.
                    debug_assert_eq!(regs.rip % 4096, u64::from(trap.offset) + PASSED_OVER);
                    vcpu.set_regs(&regs)?;
                }
                // The step was interrupted before it was done: it is still to be done alone.
                Some(_) if self.stepping => return Ok(()),
                Some(_) => {}
                // Without a trap the first instruction is back in its place: it just runs.
                None => {
                    self.armed |= self.stepping;
                    self.stepping = false;
                }
            }
            let inject = std::mem::take(&mut self.inject);
            if self.armed == trap.is_some() && !inject {
                return Ok(());
            }
            let mut debug = kvm_guest_debug::default();
            if trap.is_some() {
                debug.control = KVM_GUESTDBG_ENABLE | KVM_GUESTDBG_USE_SW_BP;
            }
            if inject {
                debug.control |= KVM_GUESTDBG_ENABLE | KVM_GUESTDBG_INJECT_BP;
            }
            vcpu.set_guest_debug(&debug)?;
            self.armed = trap.is_some() && !inject;
            Ok(())
        }

        /// The processor came to a breakpoint: whether it is the trap.
        pub fn stopped(
            &mut self,
            vcpu: &VcpuFd,
            guest: &impl GuestMemoryBackend,
            trap: Option<Trap>,
        ) -> Result<bool, kvm_ioctls::Error> {
            if std::mem::take(&mut self.stepping) {
                if let Some(trap) = trap {
                    put(guest, trap, BREAKPOINT)?;
                }
                return Ok(false);
            }
            let at = sample(vcpu, guest)?;
            let here = at.page.map(|page| GuestAddress(page * 4096 + at.address % 4096));
            self.over = trap.is_some_and(|trap| Some(trap.at()) == here);
            // The byte may have been put back since the processor came to it: then it goes on as if nothing was.
            let still = here.is_some_and(|here| guest.read_obj::<u8>(here).is_ok_and(|byte| byte == BREAKPOINT));
            self.inject = !self.over && still;
            Ok(self.over)
        }

        /// The trap is still to be hit: another processor was caught first.
        pub fn again(&mut self) {
            self.over = false;
        }
    }

    fn put(guest: &impl GuestMemoryBackend, trap: Trap, byte: u8) -> Result<(), kvm_ioctls::Error> {
        guest.write_obj(byte, trap.at()).map_err(|_| kvm_ioctls::Error::new(libc::EFAULT))
    }

    pub fn sample(
        vcpu: &VcpuFd,
        guest: &impl GuestMemoryBackend,
    ) -> Result<Sample, kvm_ioctls::Error> {
        let address = vcpu.get_regs()?.rip;
        let special = vcpu.get_sregs()?;
        Ok(Sample {
            address,
            page: page(guest, special.cr3, special.cr4, address),
            user: special.ss.dpl == 3,
        })
    }

    const PRESENT: u64 = 1;
    const LARGE: u64 = 1 << 7;
    const FIVE_LEVELS: u64 = 1 << 12;
    const FRAME: u64 = 0x000f_ffff_ffff_f000;

    /// The memory page that `address` leads to. KVM_TRANSLATE does not say it of a program's address: it looks as the
    /// kernel would, which SMAP forbids to read a program's pages.
    pub(super) fn page(
        guest: &impl GuestMemoryBackend,
        cr3: u64,
        cr4: u64,
        address: u64,
    ) -> Option<u64> {
        let mut table = cr3 & FRAME;
        let mut shift = if cr4 & FIVE_LEVELS == 0 { 39 } else { 48 };
        loop {
            let at = table + ((address >> shift) & 511) * 8;
            let entry: u64 = guest.read_obj(GuestAddress(at)).ok()?;
            if entry & PRESENT == 0 {
                return None;
            }
            if shift == 12 || (shift <= 30 && entry & LARGE != 0) {
                let within = (1 << shift) - 1;
                return Some((entry & FRAME & !within | address & within) >> 12);
            }
            table = entry & FRAME;
            shift -= 9;
        }
    }
}

#[cfg(target_arch = "x86_64")]
pub use x86::sample;

#[cfg(not(target_arch = "x86_64"))]
impl Watch {
    pub fn ready(
        &mut self,
        _vcpu: &VcpuFd,
        _guest: &impl vm_memory::GuestMemoryBackend,
        _trap: Option<Trap>,
    ) -> Result<(), kvm_ioctls::Error> {
        Ok(())
    }

    pub fn stopped(
        &mut self,
        _vcpu: &VcpuFd,
        _guest: &impl vm_memory::GuestMemoryBackend,
        _trap: Option<Trap>,
    ) -> Result<bool, kvm_ioctls::Error> {
        Ok(false)
    }

    pub fn again(&mut self) {}
}

#[cfg(not(target_arch = "x86_64"))]
pub fn sample(
    _vcpu: &VcpuFd,
    _guest: &impl vm_memory::GuestMemoryBackend,
) -> Result<Sample, kvm_ioctls::Error> {
    Err(kvm_ioctls::Error::new(libc::EOPNOTSUPP))
}

#[cfg(all(test, target_arch = "x86_64"))]
mod tests {
    use vm_memory::{Bytes as _, GuestAddress, GuestMemoryMmap};

    use super::x86::page;

    #[test]
    fn only_a_first_instruction_that_does_nothing_can_be_passed_over() {
        assert!(super::does_nothing([0xf3, 0x0f, 0x1e, 0xfa]));
        assert!(super::does_nothing([0xeb, 0xf7, 0xcc, 0xcc]));
        assert!(!super::does_nothing([0x55, 0x48, 0x89, 0xe5]));
        assert!(!super::does_nothing([0xeb, 0xf7, 0x90, 0x90]));
    }

    #[test]
    fn a_programs_address_leads_to_its_page_through_small_and_large_entries() {
        let guest = GuestMemoryMmap::<()>::from_ranges(&[(GuestAddress(0), 1 << 16)]).unwrap();
        let put = |at: u64, entry: u64| guest.write_obj(entry, GuestAddress(at)).unwrap();
        // The tables are at 0x1000 to 0x4000; bit 63 forbids running, and says nothing of the place.
        put(0x1000 + 0xff * 8, 0x2007);
        put(0x2000, 0x3007);
        put(0x3000 + 8, 0x4007);
        put(0x4000 + 2 * 8, 1 << 63 | 0xabc_d007);
        put(0x3000 + 2 * 8, 0x4000_0087);
        let program = 0xff_u64 << 39;
        assert_eq!(page(&guest, 0x1000, 0, program | 0x20_2345), Some(0xabcd));
        assert_eq!(page(&guest, 0x1000, 0, program | 0x40_5678), Some(0x4_0005));
        assert_eq!(page(&guest, 0x1000, 0, program | 0x20_3000), None);
        put(0x5000, 0x1007);
        assert_eq!(page(&guest, 0x5000, 1 << 12, program | 0x20_2345), Some(0xabcd));
    }
}
