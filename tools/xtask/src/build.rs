use crate::config::Selection;
use crate::{Arch, PROJECT_DIR};
use os_xtask_utils::{dir, Cargo, CommandExt, Ext, Qemu};
use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    fs,
    path::PathBuf,
    str::FromStr,
};

#[derive(Clone, Args)]
pub(crate) struct BuildArgs {
    /// Build selection: `<product>.<board>` (e.g., "petal.qemu-aarch64").
    /// Reads the board from configs/boards/ and the product from
    /// configs/products/. A bare board name (e.g., "qemu-aarch64") is
    /// deprecated legacy syntax that uses the board's default product.
    /// If omitted, uses the selection saved by `cargo zcore set`.
    #[clap(long, short)]
    pub machine: Option<String>,
    /// Flavour: "linux" to add Linux emulation. Omit for Zircon only.
    /// If not set, uses the product's `flavour`.
    #[clap(long)]
    pub flavour: Option<String>,
    /// Build as debug mode.
    #[clap(long)]
    pub debug: bool,
    /// Extra cargo features to enable (comma-separated).
    #[clap(long)]
    pub extra_features: Option<String>,
}

#[derive(Args)]
pub(crate) struct OutArgs {
    #[clap(flatten)]
    build: BuildArgs,
    /// The file to save asm.
    #[clap(short, long)]
    output: Option<PathBuf>,
}

#[derive(Args)]
pub(crate) struct QemuArgs {
    /// Build selection: `<product>.<board>` (e.g., "petal.qemu-aarch64").
    /// The board must have a [qemu] section. If omitted, uses the
    /// selection saved by `cargo zcore set`.
    #[clap(long, short)]
    machine: Option<String>,
    /// Flavour: "linux" to add Linux emulation. Omit for Zircon only.
    #[clap(long)]
    flavour: Option<String>,
    /// Build as debug mode.
    #[clap(long)]
    debug: bool,
    /// Log level (error, warn, info, debug, trace).
    /// Default: the product's `log` field.
    #[clap(long)]
    log: Option<String>,
    /// Number of hart (SMP for Symmetrical Multiple Processor).
    #[clap(long)]
    smp: Option<u8>,
    /// Port for gdb to connect. If set, qemu will block and wait gdb to connect.
    #[clap(long)]
    gdb: Option<u16>,
    /// Path to a custom rootfs image (SFS format). Overrides the
    /// default built rootfs. The kernel doesn't care what's in the
    /// image -- it just mounts it and runs ROOTPROC.
    #[clap(long)]
    rootfs_image: Option<PathBuf>,
    /// QEMU display backend (e.g. "cocoa", "sdl", "gtk"). Default:
    /// none — headless with serial on stdio. When set, the QEMU
    /// display window opens (the board's framebuffer renders there
    /// once the graphics driver binds) and serial is redirected to a
    /// file so the terminal is not consumed.
    #[clap(long)]
    display: Option<String>,
}

#[derive(Args)]
pub(crate) struct GdbArgs {
    /// Build selection: `<product>.<board>`.
    #[clap(long, short)]
    machine: Option<String>,
    #[clap(long)]
    port: u16,
}

pub(crate) struct BuildConfig {
    arch: Arch,
    /// The resolved selection (product + board) -- determines the
    /// output directory and generated target-spec JSON name.
    selection: Selection,
    /// Whether this is a libos (host-native) build.
    is_libos: bool,
    debug: bool,
    pub(crate) env: HashMap<OsString, OsString>,
    pub(crate) features: HashSet<String>,
    /// Path to the generated rustc target spec JSON.
    target_json: PathBuf,
    /// Number of CPU cores from the board config.
    cores: u8,
    /// Features for the UEFI stub build (from board config stub-features).
    stub_features: Vec<String>,
}

impl BuildConfig {
    pub fn from_args(args: BuildArgs) -> Self {
        let selection = Selection::resolve(args.machine.as_deref());

        // Determine flavour: CLI override > product definition.
        // Supports comma-separated list for multiple flavours
        // (e.g. "linux" to add Linux emulation).
        let flavour = args
            .flavour
            .clone()
            .unwrap_or_else(|| selection.product.flavour.clone());

        let is_libos = selection.board.arch == "host";
        let arch = if is_libos {
            Arch::host()
        } else {
            Arch::from_str(&selection.board.arch).unwrap_or_else(|_| {
                panic!(
                    "Unknown arch '{}' in board '{}'",
                    selection.board.arch, selection.board_name
                )
            })
        };

        let mut features: HashSet<String> = selection.cargo_features().into_iter().collect();

        // Add extra features from CLI.
        if let Some(extra) = &args.extra_features {
            for f in extra.split(',').map(str::trim) {
                if !f.is_empty() {
                    features.insert(f.to_string());
                }
            }
        }

        let mut env = HashMap::new();

        // Zircon is always the base. "linux" adds Linux syscall emulation.
        if !flavour.is_empty() {
            for p in flavour.split(',').map(str::trim) {
                match p {
                    "linux" => {
                        features.insert("linux".to_string());
                    }
                    "" => {}
                    other => panic!(
                        "Unknown flavour '{}' — use 'linux' to add Linux emulation",
                        other
                    ),
                }
            }
        }

        // Build ZCORE_CMDLINE from the product config.
        // Environment override (e.g. from Makefile `LOG=info`) takes
        // precedence for the product-level tokens — but board-scoped
        // tokens (timer=virtual on the gicv3 board) are hardware
        // requirements and are merged back in: see merge_board_cmdline.
        let cmdline = match std::env::var("ZCORE_CMDLINE") {
            Ok(overridden) => selection.merge_board_cmdline(&overridden),
            Err(_) => selection.build_cmdline(None),
        };
        env.insert("ZCORE_CMDLINE".into(), cmdline.into());

        // Pass the core count from the board config to the kernel build.
        // Used by hal-impl and executor to size per-CPU data structures.
        env.insert(
            "ZCORE_MAX_CPUS".into(),
            selection.board.cores.to_string().into(),
        );

        // Pass the linker script path so build.rs can track it for
        // rebuild-on-change. Without this, linker script edits would
        // not trigger a kernel rebuild.
        if !selection.board.linker_script.is_empty() {
            env.insert(
                "ZCORE_LINKER_SCRIPT".into(),
                selection.board.linker_script.clone().into(),
            );
        }

        // Generate the rustc target spec JSON (not needed for libos).
        // The JSON is named after the full selection so cargo keeps an
        // independent build directory per product.board pair.
        let target_json = if is_libos {
            // LibOS uses the host's native target -- no JSON needed.
            PathBuf::new()
        } else {
            selection.write_target_json()
        };

        // Zircon is always the base — build userstart and petal ZBI
        // unless already provided via environment.
        // Skip on riscv64: zircon-abi has compile_error! for 8-arg syscalls.
        if !matches!(arch, Arch::Riscv64) {
            if selection.product.rootfs_contents == "fuchsia" {
                // Fuchsia userspace (issue #523): embed the artifacts
                // imported by `make fuchsia-import` — Fuchsia's real
                // userboot as the first process, the matching vDSO,
                // and the full ZBI (userboot unpacks its bootfs).
                // Env overrides still win, as with the petal defaults;
                // validate whichever path is actually selected.
                let dir = crate::rootfs::fuchsia_prebuilt_dir(arch);
                let select = |var: &str, file: &str| -> PathBuf {
                    match std::env::var(var) {
                        Ok(val) => val.into(),
                        Err(_) => dir.join(file),
                    }
                };
                let userboot = select("USERSTART_ELF", "userboot.elf");
                // The core/terminal/workbench products snapshot only the
                // ZBI + system image under prebuilt/fuchsia/<arch>/<product>;
                // userboot/vDSO are shared with the bringup import.
                let zbi = match std::env::var("USERSPACE_ZBI") {
                    Ok(val) => PathBuf::from(val),
                    Err(_) => match selection.product.fuchsia_product.as_deref() {
                        Some(product) => dir.join(product).join("fuchsia.zbi"),
                        None => dir.join("fuchsia.zbi"),
                    },
                };
                let vdso = select("VDSO_BIN", "vdso.elf");
                for path in [&userboot, &zbi, &vdso] {
                    assert!(
                        path.is_file(),
                        "fuchsia product requires {} — run `make fuchsia-import` \
                         (see docs/fuchsia.md; artifacts come from a Fuchsia build)",
                        path.display()
                    );
                }
                env.insert("USERSTART_ELF".into(), userboot.into_os_string());
                env.insert("USERSPACE_ZBI".into(), zbi.into_os_string());
                env.insert("VDSO_BIN".into(), vdso.into_os_string());
            } else {
                if let Ok(val) = std::env::var("USERSTART_ELF") {
                    env.insert("USERSTART_ELF".into(), val.into());
                } else {
                    let userstart_path = crate::petal::build_userstart(arch);
                    env.insert("USERSTART_ELF".into(), userstart_path.into_os_string());
                }
                if let Ok(val) = std::env::var("USERSPACE_ZBI") {
                    env.insert("USERSPACE_ZBI".into(), val.into());
                } else {
                    // See petal::zbi_bin_for: boards without a rootfs boot
                    // the product's init program from the embedded ZBI.
                    let zbi_bin = crate::petal::zbi_bin_for(&selection.product.root_proc);
                    let zbi_path = crate::petal::build_petal_zbi(arch, zbi_bin);
                    env.insert("USERSPACE_ZBI".into(), zbi_path.into_os_string());
                }
            }
        }

        // The `riscv` crate gates CSR access behind `cfg(riscv)`.
        // Custom JSON target specs don't automatically set this flag,
        // so we add it via RUSTFLAGS for riscv64 targets.
        if matches!(arch, Arch::Riscv64) && !is_libos {
            let mut flags = std::env::var("RUSTFLAGS").unwrap_or_default();
            if !flags.contains("--cfg riscv") {
                if !flags.is_empty() {
                    flags.push(' ');
                }
                flags.push_str("--cfg riscv");
            }
            env.insert("RUSTFLAGS".into(), flags.into());
        }

        // LibOS: give each selection its own cargo target directory so
        // products don't clobber each other's host-build artifacts
        // (there is no per-selection target-spec JSON for host builds).
        if is_libos {
            env.insert(
                "CARGO_TARGET_DIR".into(),
                PROJECT_DIR
                    .join("target")
                    .join(selection.name())
                    .into_os_string(),
            );
        }

        let stub_features = selection.board.stub_features.clone();
        let cores = selection.board.cores;

        Self {
            arch,
            selection,
            is_libos,
            debug: args.debug,
            env,
            features,
            target_json,
            cores,
            stub_features,
        }
    }

    #[inline]
    pub(crate) fn target_file_path(&self) -> PathBuf {
        PROJECT_DIR
            .join("target")
            .join(self.selection.name())
            .join(if self.debug { "debug" } else { "release" })
            .join("kernel")
    }

    pub fn invoke(&self, cargo: impl FnOnce() -> Cargo) {
        let mut cargo = cargo();
        cargo.package("kernel").features(false, &self.features);
        if self.is_libos {
            // LibOS builds with the host's native target -- no custom
            // target spec, no build-std.
        } else {
            cargo
                .target(&self.target_json)
                .args(["-Z", "json-target-spec"])
                .args(["-Z", "build-std=core,alloc"])
                .args(["-Z", "build-std-features=compiler-builtins-mem"]);
        }
        cargo.conditional(!self.debug, |cargo| {
            cargo.release();
        });
        for (key, val) in &self.env {
            println!("set build env: {key:?} : {val:?}");
            cargo.env(key, val);
        }
        cargo.invoke();
    }

    pub fn bin(&self, output: Option<PathBuf>) -> PathBuf {
        // Recursively build
        self.invoke(Cargo::build);
        // Determine output path
        let obj = self.target_file_path();
        let out = output.unwrap_or_else(|| obj.with_extension("bin"));
        // Generate
        println!("strip kernel to {}", out.display());
        dir::create_parent(&out).unwrap();
        let mut objcopy = Ext::new(crate::petal::find_objcopy());
        // riscv64 requires explicit --binary-architecture for objcopy
        if matches!(self.arch, Arch::Riscv64) {
            objcopy.arg("--binary-architecture=riscv64");
        }
        objcopy
            .arg(obj)
            .args(["--strip-all", "-O", "binary"])
            .arg(&out)
            .invoke();
        out
    }
}

impl OutArgs {
    /// Dumps disassembly.
    pub fn asm(self) {
        let Self { build, output } = self;
        let build = BuildConfig::from_args(build);
        // Recursively build
        build.invoke(Cargo::build);
        // Determine output path
        let obj = build.target_file_path();
        let out = output.unwrap_or_else(|| PROJECT_DIR.join("target/kernel.asm"));
        // Generate
        println!("Asm file dumps to '{}'.", out.display());
        dir::create_parent(&out).unwrap();
        fs::write(
            out,
            Ext::new(crate::petal::find_objdump())
                .arg(obj)
                .arg("-d")
                .output()
                .stdout,
        )
        .unwrap();
    }

    /// Generates bin file.
    #[inline]
    pub fn bin(self) -> PathBuf {
        let Self { build, output } = self;
        BuildConfig::from_args(build).bin(output)
    }
}

impl QemuArgs {
    /// Launches in qemu.
    pub fn qemu(self) {
        // Build the kernel -- flavour comes from the product or --flavour override.
        let mut build_config = BuildConfig::from_args(BuildArgs {
            extra_features: None,
            machine: self.machine.clone(),
            flavour: self.flavour.clone(),
            debug: self.debug,
        });
        let selection_name = build_config.selection.name();
        let manifest =
            crate::rootfs::Manifest::parse(&build_config.selection.product.rootfs_contents);

        // Provide a rootfs for the manifests that use one. The Fuchsia
        // manifest boots from the ZBI embedded in the kernel
        // (USERSPACE_ZBI), so it has no ramdisk/initrd rootfs; its
        // build_image() call still validates the imported artifacts.
        let needs_rootfs = !matches!(manifest, crate::rootfs::Manifest::Fuchsia);
        let arch = build_config.arch;
        let arch_str = arch.name();

        // Determine the rootfs image path: custom or manifest default.
        let rootfs_img = if let Some(ref custom) = self.rootfs_image {
            if !custom.is_file() {
                panic!(
                    "Custom rootfs image is not a regular file: {}",
                    custom.display()
                );
            }
            println!("Using custom rootfs image: {}", custom.display());
            custom.clone()
        } else {
            // Build the rootfs image selected by the product's
            // rootfs-contents manifest.
            manifest.build_image(arch)
        };

        let obj = build_config.target_file_path();
        // Override the cmdline with --log if specified (QemuArgs has a --log flag).
        // The ZCORE_CMDLINE was already set by BuildConfig::from_args() using
        // the product config. If --log was explicitly passed, rebuild with that
        // log level. If ZCORE_CMDLINE came from the environment, don't override.
        if std::env::var("ZCORE_CMDLINE").is_err() && self.log.is_some() {
            let cmdline = build_config.selection.build_cmdline(self.log.as_deref());
            build_config
                .env
                .insert("ZCORE_CMDLINE".into(), cmdline.into());
        }

        // Zircon userstart+ZBI are already built by BuildConfig::from_args().

        // Build the stripped raw binary for raw boot paths.
        // UEFI boot uses the ELF directly (not the raw binary).
        let bin = if !build_config.features.contains("uefi-boot") {
            build_config.bin(None)
        } else {
            // UEFI path doesn't need raw binary — skip objcopy
            build_config.target_file_path()
        };
        // Set qemu arguments
        let mut qemu = Qemu::system(arch_str);
        // QEMU launch parameters come from the board's [qemu] section.
        let qemu_cfg = build_config
            .selection
            .board
            .qemu
            .clone()
            .unwrap_or_else(|| {
                panic!(
                    "board '{}' has no [qemu] section — it cannot be launched in QEMU",
                    build_config.selection.board_name
                )
            });
        qemu.args(["-m", &qemu_cfg.memory])
            .arg("-no-reboot")
            .optional(&self.smp, |qemu, smp| {
                qemu.args(["-smp", &smp.to_string()]);
            });
        // Display: headless by default (serial on stdio via
        // -nographic). With --display <backend>, open the QEMU window
        // and redirect serial to a log file so the terminal stays
        // usable — the board's framebuffer renders in the window once
        // the graphics driver binds (Linux CI machines have no
        // display backends, so headless stays the default).
        let serial_log = PathBuf::from("qemu-serial.log");
        let serial_spec = match &self.display {
            Some(backend) => {
                qemu.args(["-display", backend]);
                println!(
                    "QEMU display: {} (serial -> {})",
                    backend,
                    serial_log.display()
                );
                format!("file:{}", serial_log.display())
            }
            None => {
                qemu.args(["-display", "none"]);
                qemu.arg("-nographic");
                "mon:stdio".to_string()
            }
        };
        // Use target core count if no CLI override
        if self.smp.is_none() && build_config.cores > 1 {
            qemu.args(["-smp", &build_config.cores.to_string()]);
        }
        match arch {
            Arch::Riscv64 => {
                qemu.args(["-machine", &qemu_cfg.machine])
                    .arg("-kernel")
                    .arg(&bin)
                    .args(["-bios", "default"])
                    .arg("-serial")
                    .arg(&serial_spec);
                if needs_rootfs || self.rootfs_image.is_some() {
                    // Pass rootfs image as initrd
                    qemu.arg("-initrd").arg(&rootfs_img);
                }
            }
            Arch::X86_64 => {
                // Create a bootable BIOS disk image using the x86-bootimage tool
                let disk_image = PROJECT_DIR
                    .join("target")
                    .join(&selection_name)
                    .join(if self.debug { "debug" } else { "release" })
                    .join("boot.img");

                let bootimage_tool =
                    PROJECT_DIR.join("tools/x86-bootimage/target/release/x86-bootimage");
                if !bootimage_tool.exists() {
                    println!("Building x86-bootimage tool...");
                    let status = std::process::Command::new("cargo")
                        .args(["build", "--release"])
                        .arg("--manifest-path")
                        .arg(PROJECT_DIR.join("tools/x86-bootimage/Cargo.toml"))
                        .status()
                        .expect("failed to build x86-bootimage tool");
                    if !status.success() {
                        panic!("x86-bootimage tool build failed");
                    }
                }

                println!("Creating x86_64 boot image...");
                let mut cmd = std::process::Command::new(&bootimage_tool);
                cmd.arg(&obj).arg(&disk_image);

                // Embed the rootfs SFS image as a ramdisk in the boot image.
                // The bootloader loads it into physical memory and exposes it
                // via BootInfo.ramdisk_addr / ramdisk_len.
                if needs_rootfs || self.rootfs_image.is_some() {
                    if rootfs_img.exists() {
                        cmd.arg("--ramdisk").arg(&rootfs_img);
                    } else {
                        eprintln!(
                            "WARNING: rootfs image not found at {}.\n\
                             The kernel will boot but panic when trying to mount rootfs.\n\
                             Build it first with: cargo rootfs --arch x86_64",
                            rootfs_img.display()
                        );
                    }
                }

                let status = cmd.status().expect("failed to run x86-bootimage");
                if !status.success() {
                    panic!("boot image creation failed");
                }

                // The bootimage tool creates a UEFI disk image.
                // Boot via OVMF (edk2) firmware.
                let edk2_paths = [
                    "/opt/homebrew/share/qemu/edk2-x86_64-code.fd",
                    "/usr/share/qemu/edk2-x86_64-code.fd",
                    "/usr/share/OVMF/OVMF_CODE.fd",
                ];
                let edk2 = edk2_paths
                    .iter()
                    .find(|p| std::path::Path::new(p).exists())
                    .expect(
                        "edk2-x86_64-code.fd not found. Install QEMU UEFI firmware \
                         (e.g., `brew install qemu` on macOS or `apt install ovmf` on Ubuntu).",
                    );
                let cpu = qemu_cfg.cpu.clone().unwrap_or_else(|| "qemu64".to_string());
                qemu.args(["-machine", &qemu_cfg.machine])
                    .args(["-cpu", &cpu])
                    .arg("-serial")
                    .arg(&serial_spec)
                    .args([
                        "-drive",
                        &format!("if=pflash,format=raw,readonly=on,file={}", edk2),
                    ])
                    .args([
                        "-drive",
                        &format!("format=raw,file={}", disk_image.display()),
                    ]);
            }
            Arch::Aarch64 if build_config.features.contains("uefi-boot") => {
                // UEFI boot: create an ESP disk image with the kernel,
                // initrd, DTB, and UEFI stub, then boot via edk2 firmware.
                let release_dir = PROJECT_DIR
                    .join("target")
                    .join(&selection_name)
                    .join(if self.debug { "debug" } else { "release" });

                // Build UEFI stub
                let stub_efi = PROJECT_DIR
                    .join("tools/aarch64-uefi-stub/target/aarch64-unknown-uefi/release/aarch64-uefi-stub.efi");
                println!("Building aarch64 UEFI stub...");
                let mut stub_cmd = std::process::Command::new("cargo");
                stub_cmd
                    .args(["build", "--release"])
                    .arg("--manifest-path")
                    .arg(PROJECT_DIR.join("tools/aarch64-uefi-stub/Cargo.toml"))
                    .arg("--target")
                    .arg("aarch64-unknown-uefi");
                if !build_config.stub_features.is_empty() {
                    stub_cmd
                        .arg("--features")
                        .arg(build_config.stub_features.join(","));
                }
                let status = stub_cmd.status().expect("failed to build UEFI stub");
                if !status.success() {
                    panic!("UEFI stub build failed");
                }

                // Strip kernel
                let kernel_stripped = release_dir.join("kernel.stripped");
                let objcopy_status = std::process::Command::new("llvm-objcopy")
                    .args(["--strip-debug"])
                    .arg(&obj)
                    .arg(&kernel_stripped)
                    .status();
                if objcopy_status.map_or(true, |s| !s.success()) {
                    // Try rust-objcopy as fallback
                    let _ = std::process::Command::new("rust-objcopy")
                        .args(["--strip-debug"])
                        .arg(&obj)
                        .arg(&kernel_stripped)
                        .status();
                }

                // Generate DTB from QEMU
                let dtb_path = release_dir.join("virt.dtb");
                let _ = std::process::Command::new(format!("qemu-system-{}", arch_str))
                    .arg("-M")
                    .arg(format!("virt,dumpdtb={}", dtb_path.display()))
                    .args(["-cpu", "cortex-a72", "-m", "2G", "-smp", "1"])
                    .output();

                // Create ESP image
                let esp_img = release_dir.join("esp.img");
                let vars_fd = release_dir.join("vars.fd");
                println!("Creating UEFI ESP image...");
                // Create 128 MB FAT32 image
                let _ = std::process::Command::new("dd")
                    .args([
                        "if=/dev/zero",
                        &format!("of={}", esp_img.display()),
                        "bs=1M",
                        "count=128",
                    ])
                    .output();
                let mformat_out = std::process::Command::new("mformat")
                    .args(["-i", esp_img.to_str().unwrap(), "-F", "::"])
                    .output()
                    .expect("failed to run mformat - is mtools installed?");
                if !mformat_out.status.success() {
                    panic!(
                        "mformat failed: {}",
                        String::from_utf8_lossy(&mformat_out.stderr)
                    );
                }
                let _ = std::process::Command::new("mmd")
                    .args(["-i", esp_img.to_str().unwrap(), "::/EFI"])
                    .output();
                let _ = std::process::Command::new("mmd")
                    .args(["-i", esp_img.to_str().unwrap(), "::/EFI/BOOT"])
                    .output();
                let mcopy_stub_out = std::process::Command::new("mcopy")
                    .args(["-i", esp_img.to_str().unwrap()])
                    .arg(stub_efi.to_str().unwrap())
                    .arg("::/EFI/BOOT/BOOTAA64.EFI")
                    .output()
                    .expect("failed to run mcopy - is mtools installed?");
                if !mcopy_stub_out.status.success() {
                    panic!(
                        "mcopy UEFI stub failed: {}",
                        String::from_utf8_lossy(&mcopy_stub_out.stderr)
                    );
                }
                let mcopy_kernel_out = std::process::Command::new("mcopy")
                    .args(["-i", esp_img.to_str().unwrap()])
                    .arg(kernel_stripped.to_str().unwrap())
                    .arg("::/kernel")
                    .output()
                    .expect("failed to run mcopy - is mtools installed?");
                if !mcopy_kernel_out.status.success() {
                    panic!(
                        "mcopy kernel failed: {}",
                        String::from_utf8_lossy(&mcopy_kernel_out.stderr)
                    );
                }
                if rootfs_img.exists() {
                    let _ = std::process::Command::new("mcopy")
                        .args(["-i", esp_img.to_str().unwrap()])
                        .arg(rootfs_img.to_str().unwrap())
                        .arg("::/initrd.img")
                        .output();
                }
                if dtb_path.exists() {
                    let _ = std::process::Command::new("mcopy")
                        .args(["-i", esp_img.to_str().unwrap()])
                        .arg(dtb_path.to_str().unwrap())
                        .arg("::/virt.dtb")
                        .output();
                }
                // Create empty NVRAM
                let _ = std::process::Command::new("dd")
                    .args([
                        "if=/dev/zero",
                        &format!("of={}", vars_fd.display()),
                        "bs=1M",
                        "count=64",
                    ])
                    .output();

                // Find edk2 firmware
                let edk2_paths = [
                    "/opt/homebrew/share/qemu/edk2-aarch64-code.fd",
                    "/usr/share/qemu/edk2-aarch64-code.fd",
                    "/usr/share/AAVMF/AAVMF_CODE.fd",
                    // Ubuntu's qemu-efi-aarch64 package (installed by make setup)
                    "/usr/share/qemu-efi-aarch64/QEMU_EFI.fd",
                ];
                let edk2 = edk2_paths
                    .iter()
                    .find(|p| std::path::Path::new(p).exists())
                    .expect("edk2-aarch64-code.fd not found. Install QEMU UEFI firmware.");

                let cpu = qemu_cfg
                    .cpu
                    .clone()
                    .unwrap_or_else(|| "cortex-a72".to_string());
                qemu.args(["-machine", &qemu_cfg.machine])
                    .args(["-cpu", &cpu])
                    .args(["-nographic"])
                    .args([
                        "-drive",
                        &format!("if=pflash,format=raw,readonly=on,file={}", edk2),
                    ])
                    .args([
                        "-drive",
                        &format!("if=pflash,format=raw,file={}", vars_fd.display()),
                    ])
                    .args(["-drive", &format!("format=raw,file={}", esp_img.display())]);
            }
            Arch::Aarch64 => {
                // Direct kernel boot with raw binary. QEMU loads it at
                // RAM base (0x40000000) and passes DTB pointer in x0.
                // The kernel's boot.s sets up page tables and MMU.
                let cpu = qemu_cfg
                    .cpu
                    .clone()
                    .unwrap_or_else(|| "cortex-a72".to_string());
                qemu.args(["-machine", &qemu_cfg.machine])
                    .args(["-cpu", &cpu])
                    .arg("-kernel")
                    .arg(&bin)
                    .arg("-serial")
                    .arg(&serial_spec);
                if needs_rootfs || self.rootfs_image.is_some() {
                    // Pass rootfs image via initrd. QEMU sets
                    // linux,initrd-start/end in the DTB, which the
                    // kernel reads via parse_dtb().
                    qemu.arg("-initrd").arg(&rootfs_img);
                }
                // Zircon mode without rootfs: ZBI is linked into the kernel binary
            }
        }
        // Append any extra QEMU arguments from the board config.
        for extra in &qemu_cfg.extra {
            qemu.arg(extra);
        }
        qemu.optional(&self.gdb, |qemu, port| {
            qemu.args(["-S", "-gdb", &format!("tcp::{port}")]);
        })
        .invoke();
    }
}

impl GdbArgs {
    pub fn gdb(&self) {
        let selection = Selection::resolve(self.machine.as_deref());
        let arch = Arch::from_str(&selection.board.arch).expect("unknown arch");
        match arch {
            Arch::Riscv64 => {
                Ext::new("riscv64-unknown-elf-gdb")
                    .args(["-ex", &format!("target remote localhost:{}", self.port)])
                    .invoke();
            }
            Arch::Aarch64 => {
                Ext::new("aarch64-none-linux-gnu-gdb")
                    .args(["-ex", &format!("target remote localhost:{}", self.port)])
                    .invoke();
            }
            Arch::X86_64 => {
                Ext::new("gdb")
                    .args(["-ex", &format!("target remote localhost:{}", self.port)])
                    .invoke();
            }
        }
    }
}
