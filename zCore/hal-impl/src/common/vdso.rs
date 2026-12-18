use crate::PAGE_SIZE;
use core::fmt::{Debug, Error, Formatter};
use git_version::git_version;

/// This struct contains constants that are initialized by the kernel
/// once at boot time.  From the vDSO code's perspective, they are
/// read-only data that can never change.  Hence, no synchronization is
/// required to read them.
/// Matches Fuchsia's `struct vdso_constants` from
/// `zircon/kernel/lib/userabi/include/lib/userabi/vdso-constants.h`.
///
/// The Fuchsia vDSO has a `DATA_CONSTANTS` page at a fixed offset
/// (typically `0x8000`) that the kernel populates at boot time.
#[repr(C)]
#[derive(Debug)]
pub struct VdsoConstants {
    /// Maximum number of CPUs that might be online during the lifetime
    /// of the booted system.
    pub max_num_cpus: u32,
    /// Bit map indicating features.
    pub features: Features,
    /// Number of bytes in a data cache line.
    pub dcache_line_size: u32,
    /// Number of bytes in an instruction cache line.
    pub icache_line_size: u32,
    /// System page size in bytes.
    pub page_size: u32,
    /// Padding for alignment.
    pub padding: u32,
    /// Total amount of physical memory in the system, in bytes.
    pub physmem: u64,
    /// Actual length of `version_string`, not including the NUL terminator.
    pub version_string_len: u64,
    /// A NUL-terminated UTF-8 string returned by `zx_system_get_version_string`.
    pub version_string: VersionString,
}

/// Bit map indicating features.
///
/// For specific feature bits, see zircon/features.h.
#[repr(C)]
#[derive(Debug)]
pub struct Features {
    pub cpu: u32,
    /// Total amount of debug registers available in the system.
    pub hw_breakpoint_count: u32,
    pub hw_watchpoint_count: u32,
    /// Address tagging features bitmask.
    pub address_tagging: u32,
    /// VM related features bitmask.
    pub vm: u32,
}

impl VdsoConstants {
    /// Set version string.
    pub fn set_version_string(&mut self, s: &str) {
        let bytes = s.as_bytes();
        let len = bytes.len().min(64);
        self.version_string_len = len as u64;
        self.version_string.0[..len].copy_from_slice(&bytes[..len]);
    }
}

#[repr(C)]
pub struct VersionString([u8; 64]);

impl VersionString {
    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.0).unwrap()
    }
}

impl Default for VersionString {
    fn default() -> Self {
        VersionString([0; 64])
    }
}

impl Debug for VersionString {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result<(), Error> {
        for &c in self.0.iter().take_while(|&&c| c != 0) {
            write!(f, "{}", c as char)?;
        }
        Ok(())
    }
}

pub(crate) fn vdso_constants_template() -> VdsoConstants {
    let mut constants = VdsoConstants {
        max_num_cpus: crate::hal_fn::cpu::num_cpus() as u32,
        features: Features {
            // zx_system_get_features(ZX_FEATURE_KIND_CPU) reads this via
            // the vDSO. ZX_HAS_CPU_FEATURES (bit 0) is required, else the
            // vDSO reports NOT_SUPPORTED. aarch64 additionally reports the
            // ARMv8.0 baseline FP/ASIMD; optional ISA extensions (MOPS,
            // SVE, ...) are deliberately not claimed so tests that need
            // them skip instead of executing unsupported instructions.
            cpu: {
                #[cfg(target_arch = "aarch64")]
                {
                    (1 << 0) | (1 << 1) | (1 << 2)
                }
                #[cfg(not(target_arch = "aarch64"))]
                {
                    1 << 0
                }
            },
            hw_breakpoint_count: 0,
            hw_watchpoint_count: 0,
            // aarch64 enables TCR_EL1.TBI0 (top-byte ignore for user
            // addresses), so report the TBI feature. Fuchsia's
            // zx_system_get_features(ADDRESS_TAGGING) contract.
            address_tagging: {
                #[cfg(target_arch = "aarch64")]
                {
                    1
                }
                #[cfg(not(target_arch = "aarch64"))]
                {
                    0
                }
            },
            vm: 0,
        },
        dcache_line_size: 64,
        icache_line_size: 64,
        page_size: PAGE_SIZE as u32,
        padding: 0,
        physmem: 0,
        version_string_len: 0,
        version_string: Default::default(),
    };
    constants.set_version_string(git_version!(
        prefix = "git-",
        args = ["--always", "--abbrev=40", "--dirty=-dirty"]
    ));
    constants
}
