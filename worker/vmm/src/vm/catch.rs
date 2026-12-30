//! Stops a machine at a function, so that a tool can look at real calls. When a processor reaches the function, it
//! stops before the first instruction, and all other processors stop too, until the tool resumes them. The machine's
//! phase stays Running, so nothing that watches the machine takes it for paused.
//!
//! The first byte of the function in the machine's memory is replaced by a breakpoint. This catches every program that
//! uses the page, at any address, because each new process maps a library at a different one.
//!
//! If the instruction at that place does nothing for the original function (`endbr64`, or a door), it is skipped when
//! the processor resumes. Any other instruction is restored for a moment and executed alone. During that moment,
//! another processor can pass without being caught.

use kvm_ioctls::VcpuFd;
use vm_memory::GuestAddress;

/// Where in the machine's memory to catch processors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Trap {
    pub page: u64,
    pub offset: u32,
    /// The original byte that the breakpoint replaced.
    pub was: u8,
    /// Whether the first instruction does nothing and can be skipped.
    pub passed_over: bool,
}

impl Trap {
    pub fn at(&self) -> GuestAddress {
        GuestAddress(self.page * 4096 + u64::from(self.offset))
    }
}

/// `int3`
pub const BREAKPOINT: u8 = 0xcc;
/// The length in bytes of `endbr64`, and of a door.
const PASSED_OVER: u64 = 4;

/// Whether these four bytes are `endbr64` or a door. A door is a short jump, followed by two bytes that are never
/// reached.
pub fn does_nothing(first: [u8; 4]) -> bool {
    matches!(first, [0xf3, 0x0f, 0x1e, 0xfa] | [0xeb, _, 0xcc, 0xcc])
}

/// Bytes to change in a page that the machine has its own copy of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub at: u64,
    pub old: Vec<u8>,
    pub new: Vec<u8>,
}

/// Where a processor was when it was sampled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    pub address: u64,
    /// The memory page of the address, if it is mapped.
    pub page: Option<u64>,
    /// Whether it was running a program and not the guest kernel.
    pub user: bool,
}

/// The state of the trap for one processor's thread.
#[derive(Debug, Default)]
pub struct Watch {
    armed: bool,
    /// It was caught and resumes with the function's first instruction.
    over: bool,
    /// It is executing that one instruction while the breakpoint is removed.
    stepping: bool,
    /// The breakpoint belongs to the machine itself, so the guest must receive it.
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
        /// Prepares the processor to resume, and updates its debug state to match `trap`. Called before each run.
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
                    // The processor can be somewhere else only if something else changed its registers, which never
                    // happens here.
                    debug_assert_eq!(regs.rip % 4096, u64::from(trap.offset) + PASSED_OVER);
                    vcpu.set_regs(&regs)?;
                }
                // The single step was interrupted before it finished. It must still run alone.
                Some(_) if self.stepping => return Ok(()),
                Some(_) => {}
                // Without a trap, the original first instruction is back in place and runs normally.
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

        /// Handles a breakpoint. Returns whether it was the trap.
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
            // The byte may have been restored after the processor hit it. Then the processor resumes normally.
            let still = here.is_some_and(|here| guest.read_obj::<u8>(here).is_ok_and(|byte| byte == BREAKPOINT));
            self.inject = !self.over && still;
            Ok(self.over)
        }

        /// The processor must reach the trap again, because another processor was caught first.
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

    /// The memory page that `address` maps to. KVM_TRANSLATE cannot be used for a program's address: it checks access
    /// as the kernel, and SMAP forbids the kernel to read a program's pages.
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
        // The tables are at 0x1000 to 0x4000. Bit 63 forbids execution and is not part of the address.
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
