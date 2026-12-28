//! Supported architecture definitions.

use crate::{commands::wget, LinuxRootfs, XError, ARCHS, TARGET};
use os_xtask_utils::{dir, CommandExt, Tar};
use std::{path::PathBuf, str::FromStr};

/// Supported CPU architectures.
#[derive(Clone, Copy)]
pub(crate) enum Arch {
    Riscv64,
    X86_64,
    Aarch64,
}

impl Arch {
    /// Returns the `Arch` matching the host machine's architecture.
    pub fn host() -> Self {
        if cfg!(target_arch = "x86_64") {
            Self::X86_64
        } else if cfg!(target_arch = "aarch64") {
            Self::Aarch64
        } else if cfg!(target_arch = "riscv64") {
            Self::Riscv64
        } else {
            panic!("unsupported host architecture for libos")
        }
    }

    /// Returns the name of Arch.
    #[inline]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Riscv64 => "riscv64",
            Self::X86_64 => "x86_64",
            Self::Aarch64 => "aarch64",
        }
    }

    /// Returns the path to store arch-dependent files from network.
    #[inline]
    pub fn origin(&self) -> PathBuf {
        ARCHS.join(self.name())
    }

    /// Returns the path to cache arch-dependent generated files durning processes.
    #[inline]
    pub fn target(&self) -> PathBuf {
        TARGET.join(self.name())
    }

    /// Returns the path to a linux musl toolchain.
    ///
    /// On macOS, uses the Homebrew-installed `musl-cross` toolchain (under
    /// `$(brew --prefix musl-cross)/libexec`), which has the same internal
    /// directory layout as the downloaded archive.
    ///
    /// On Linux, downloads the pre-built toolchain archive from GitHub.
    pub fn linux_musl_cross(&self) -> PathBuf {
        // On macOS, use the Homebrew-installed toolchain instead of
        // downloading a Linux ELF archive that cannot execute on Darwin.
        if cfg!(target_os = "macos") {
            let prefix = std::process::Command::new("brew")
                .args(["--prefix", "musl-cross"])
                .output()
                .expect("failed to run `brew --prefix musl-cross` — is Homebrew installed?");
            assert!(
                prefix.status.success(),
                "musl-cross is not installed via Homebrew. Run: \
                 brew install FiloSottile/musl-cross/musl-cross --with-{}",
                self.name()
            );
            let prefix = String::from_utf8(prefix.stdout)
                .expect("non-UTF-8 brew output")
                .trim()
                .to_string();
            let dir = PathBuf::from(prefix).join("libexec");
            assert!(
                dir.join("bin")
                    .join(format!("{}-linux-musl-gcc", self.name()))
                    .is_file(),
                "musl-cross is installed but missing {arch}-linux-musl-gcc. \
                 Reinstall with: brew install FiloSottile/musl-cross/musl-cross --with-{arch}",
                arch = self.name()
            );
            return dir;
        }

        let name = format!("{}-linux-musl-cross", self.name().to_lowercase());

        let origin = self.origin();
        let target = self.target();

        // #1093: the toolchain archive must match BOTH the target arch
        // (which musl libc it builds) and the HOST arch (which binaries
        // can execute on the build machine). The musl-cache assets are
        // i386-hosted; on an aarch64 Linux host (ubuntu-24.04-arm
        // runners) those binaries cannot run — fetch musl.cc's
        // aarch64-hosted NATIVE toolchain instead (same prefixed
        // aarch64-linux-musl-gcc binary names, host binaries are
        // aarch64 ELF). It extracts to `*-native/`; rename to the
        // `*-cross/` layout the Makefile's PATH entry expects.
        let host = std::env::consts::ARCH; // "x86_64" | "aarch64" | ...
        let (asset, extracted) = if host == "aarch64" {
            (
                "https://github.com/andrewdavidmackenzie/kernel/releases/download/musl-cache/aarch64-linux-musl-native-v3.tgz".to_string(),
                "aarch64-linux-musl-native".to_string(),
            )
        } else {
            (
                format!(
                    "https://github.com/YdrMaster/kernel/releases/download/musl-cache/{name}.tgz"
                ),
                name.clone(),
            )
        };

        let tgz = origin.join(format!("{name}.tgz"));
        let dir = target.join(&name);

        dir::create_parent(&dir).unwrap();
        dir::rm(&dir).unwrap();

        wget(asset, &tgz);
        Tar::xf(&tgz, Some(target.clone())).invoke();

        // Native archive extracts to a different directory name; the
        // Makefile expects $(ARCH)-linux-musl-cross/bin on PATH.
        if extracted != name {
            let extracted_dir = target.join(&extracted);
            if extracted_dir.is_dir() {
                let _ = std::fs::rename(&extracted_dir, &dir);
            }
        }

        dir
    }
}

impl FromStr for Arch {
    type Err = XError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "riscv64" => Ok(Self::Riscv64),
            "x86_64" => Ok(Self::X86_64),
            "aarch64" => Ok(Self::Aarch64),
            _ => Err(XError::EnumParse {
                type_name: "Arch",
                value: s.into(),
            }),
        }
    }
}

#[derive(Clone, Copy, Args)]
pub(crate) struct ArchArg {
    /// Build architecture, `riscv64` or `x86_64`.
    #[clap(short, long)]
    pub arch: Arch,
}

impl ArchArg {
    /// Returns the [`LinuxRootfs`] object related to selected architecture.
    #[inline]
    pub fn linux_rootfs(&self) -> LinuxRootfs {
        LinuxRootfs::new(self.arch)
    }
}
