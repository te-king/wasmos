use std::fs;
use std::io::{BufRead, BufReader};
use std::num::{NonZeroU16, NonZeroU32};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Parser, ValueEnum, builder::NonEmptyStringValueParser};
use driver_qemu_exit::{ExitCode, PORT};
use ovmf_prebuilt::{Arch, FileType, Prebuilt, Source};
use tempfile::TempDir;
use wait_timeout::ChildExt;

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Architecture {
    /// PC with ISA debug-exit. Uses the bundled wasmos kernel by default.
    #[value(name = "x86_64")]
    X86_64,
    /// Arm virt board. Wasmos supports up to eight CPUs and GICv2.
    Aarch64,
}

impl Architecture {
    fn qemu(self) -> &'static str {
        match self {
            Self::X86_64 => "qemu-system-x86_64",
            Self::Aarch64 => "qemu-system-aarch64",
        }
    }

    fn boot_file(self) -> &'static str {
        match self {
            Self::X86_64 => "BOOTX64.EFI",
            Self::Aarch64 => "BOOTAA64.EFI",
        }
    }

    fn kernel(self) -> &'static Path {
        Path::new(match self {
            Self::X86_64 => env!("KERNEL_PATH"),
            Self::Aarch64 => env!("CARGO_BIN_FILE_KERNEL_kernel"),
        })
    }

    fn firmware(self) -> Arch {
        match self {
            Self::X86_64 => Arch::X64,
            Self::Aarch64 => Arch::Aarch64,
        }
    }

    fn outcome(self, code: Option<i32>) -> Result<()> {
        // Only x86 has ISA debug-exit. With -no-reboot a triple fault can
        // also exit with zero, so require the kernel's explicit success code.
        match (self, code) {
            (Self::X86_64, Some(code)) if code == ExitCode::Success.status() => Ok(()),
            (Self::X86_64, Some(code)) if code == ExitCode::Failed.status() => {
                bail!("kernel reported failure")
            }
            (Self::X86_64, Some(0)) => bail!("the machine reset or shut down without debug-exit"),
            (Self::Aarch64, Some(0)) => Ok(()),
            (_, Some(code)) => bail!("QEMU exited unexpectedly with status {code}"),
            (_, None) => bail!("QEMU was terminated by a signal"),
        }
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Iommu {
    Smmuv3,
}

/// Boot wasmos or a supplied UEFI image in QEMU.
#[derive(Debug, Parser)]
#[command(version)]
struct Options {
    /// Guest architecture.
    #[arg(long, value_enum, default_value = "x86_64")]
    arch: Architecture,

    /// External EFI image with its own serial format. x86_64 images must signal success via ISA debug-exit.
    #[arg(long, value_name = "EFI")]
    kernel: Option<PathBuf>,

    /// Replacement wasmos EFI image. Retain board defaults and verify the boot record.
    #[arg(long, value_name = "EFI", conflicts_with = "kernel")]
    wasmos_kernel: Option<PathBuf>,

    /// Virtual CPUs (wasmos on AArch64 defaults to one and accepts 1–8, others default to four).
    #[arg(long)]
    cpus: Option<NonZeroU16>,

    /// Expected logical CPU IDs for a wasmos test image with disabled CPUs.
    /// Defaults to every requested CPU. List the BSP first, then increasing IDs.
    #[arg(
        long,
        requires = "wasmos_kernel",
        conflicts_with = "kernel",
        value_delimiter = ',',
        value_name = "IDS"
    )]
    expect_ready: Option<Vec<u16>>,

    /// Guest RAM in MiB (defaults to 128 on x86_64 and 512 on aarch64).
    #[arg(long, value_name = "MIB")]
    memory: Option<NonZeroU32>,

    /// QEMU CPU model (defaults to QEMU's choice on x86_64 and cortex-a72 on aarch64).
    #[arg(long, value_name = "MODEL", value_parser = NonEmptyStringValueParser::new())]
    cpu: Option<String>,

    /// QEMU machine type (defaults to pc on x86_64 and virt on aarch64).
    #[arg(long, value_name = "TYPE", value_parser = NonEmptyStringValueParser::new())]
    machine: Option<String>,

    /// Use Device Tree instead of ACPI on the wasmos Arm virt board.
    #[arg(long, conflicts_with = "kernel")]
    no_acpi: bool,

    /// Attach an IOMMU to the wasmos Arm virt board.
    #[arg(long, value_enum, conflicts_with = "kernel")]
    iommu: Option<Iommu>,

    /// Number of VirtIO entropy devices.
    #[arg(long, default_value_t = 1, conflicts_with = "no_virtio_rng")]
    virtio_rng_count: u8,

    /// Add a QEMU EDU PCI card. Repeat for multiple cards.
    #[arg(long, action = clap::ArgAction::Count)]
    edu: u8,

    /// Omit the entropy device without changing the compiled-in drivers.
    #[arg(long)]
    no_virtio_rng: bool,

    /// Kill QEMU after this many seconds. Zero disables the timeout.
    #[arg(
        long,
        env = "WASMOS_TIMEOUT",
        default_value_t = 60,
        value_name = "SECONDS"
    )]
    timeout: u64,

    /// Override the architecture's QEMU executable.
    #[arg(long, value_name = "PATH")]
    qemu: Option<PathBuf>,

    /// Root for downloaded firmware (defaults to the user cache directory).
    #[arg(long, env = "WASMOS_OVMF_CACHE", value_name = "DIR")]
    ovmf_cache: Option<PathBuf>,

    /// Local UEFI firmware code image. Supply both images to skip the download.
    #[arg(long, requires = "ovmf_vars", value_name = "PATH")]
    ovmf_code: Option<PathBuf>,

    /// Local UEFI firmware variable store.
    #[arg(long, requires = "ovmf_code", value_name = "PATH")]
    ovmf_vars: Option<PathBuf>,
}

fn main() -> Result<()> {
    let options = Options::parse();
    let launch = options.resolve()?;
    let drive = launch.boot_drive()?;
    let (code, vars) = options.firmware()?;
    let mut command = launch.qemu_command(&code, &vars, drive.path());
    let mut qemu = command.spawn().with_context(|| {
        format!(
            "failed to launch {}",
            Path::new(command.get_program()).display()
        )
    })?;
    let timeout = (options.timeout != 0).then(|| Duration::from_secs(options.timeout));
    let status = wait_with_timeout(&mut qemu, timeout)?;
    launch.verify(status.code(), drive.path())?;
    drive.close()?;
    Ok(())
}

// Require one complete, final record. Compare against the canonical encoding
// instead of accepting partial fields, repeated IDs or unknown versions.
fn check_completion(serial: impl BufRead, ready: &[u16]) -> Result<()> {
    use wasmos_abi::boot::{SEPARATOR, Success};

    // Firmware can emit arbitrary bytes. Stream the log without retaining
    // guest output or assuming it is UTF-8 or newline-terminated.
    let mut bytes = serial.bytes();
    let mut boundary = false;
    loop {
        match bytes.next().transpose()? {
            Some(b) if b == SEPARATOR as u8 && boundary => break,
            Some(b) if b == SEPARATOR as u8 => bail!("misplaced kernel result separator"),
            Some(b) => boundary = b == b'\n',
            None => bail!("wasmos kernel did not report a boot result"),
        }
    }
    // The smoke workload runs on the BSP and the first admitted secondary.
    // Both expectations come from the launch, never from the serial stream.
    let expected = Success {
        ready,
        guests: &ready[..ready.len().min(2)],
    }
    .to_string();
    // The separator is already consumed. Read at most the expected size
    // plus CRLF and one extra byte to detect any trailing output.
    let mut record = vec![SEPARATOR as u8];
    for byte in bytes.take(expected.len() + 2) {
        record.push(byte?);
    }
    let Some(line) = record.strip_suffix(b"\n") else {
        bail!("truncated or oversized kernel boot result");
    };
    // Accept either line ending from the serial backend.
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    if line == wasmos_abi::boot::FAILED.as_bytes() {
        bail!("kernel reported failure");
    }
    if line != expected.as_bytes() {
        bail!("kernel boot result did not match {expected:?}");
    }
    Ok(())
}

/// Resolve image selection and the guest contract before staging any files.
struct Launch<'a> {
    options: &'a Options,
    image: &'a Path,
    machine: String,
    cpus: u16,
    disk_first: bool,
    expected_ready: Option<Vec<u16>>,
}

impl Options {
    fn resolve(&self) -> Result<Launch<'_>> {
        let (image, wasmos) = match self.kernel.as_deref() {
            Some(external) => (external, false),
            None => (
                self.wasmos_kernel
                    .as_deref()
                    .unwrap_or_else(|| self.arch.kernel()),
                true,
            ),
        };
        if matches!(self.arch, Architecture::X86_64) && (self.no_acpi || self.iommu.is_some()) {
            bail!("--no-acpi and --iommu require --arch aarch64");
        }
        let (machine, default_cpus) = match (self.arch, wasmos) {
            (Architecture::X86_64, _) => (self.machine.as_deref().unwrap_or("pc"), 4),
            (Architecture::Aarch64, false) => (self.machine.as_deref().unwrap_or("virt"), 4),
            (Architecture::Aarch64, true) => {
                if self.cpus.is_some_and(|n| n.get() > 8)
                    || !matches!(
                        self.machine.as_deref(),
                        None | Some("virt" | "virt,gic-version=2")
                    )
                {
                    bail!("the AArch64 wasmos kernel requires --machine virt and 1 to 8 CPUs");
                }
                ("virt,gic-version=2", 1)
            }
        };
        let mut machine = machine.to_owned();
        if self.no_acpi {
            machine.push_str(",acpi=off");
        }
        if let Some(Iommu::Smmuv3) = self.iommu {
            machine.push_str(",iommu=smmuv3");
        }
        let cpus = self.cpus.map_or(default_cpus, NonZeroU16::get);
        let expected_ready = match &self.expect_ready {
            Some(ids) => {
                if ids.first() != Some(&0)
                    || ids.iter().any(|&id| id >= cpus)
                    || ids.windows(2).any(|pair| pair[0] >= pair[1])
                {
                    bail!("--expect-ready must start at 0 and increase strictly below {cpus}");
                }
                Some(ids.clone())
            }
            None => wasmos.then(|| (0..cpus).collect()),
        };
        Ok(Launch {
            options: self,
            image,
            machine,
            cpus,
            disk_first: wasmos && matches!(self.arch, Architecture::Aarch64),
            expected_ready,
        })
    }

    // Select one complete pair. Never fill a missing half from a different board.
    fn local_firmware(
        &self,
        get: impl Fn(&str) -> Option<PathBuf>,
    ) -> Result<Option<(PathBuf, PathBuf)>> {
        if let (Some(code), Some(vars)) = (&self.ovmf_code, &self.ovmf_vars) {
            return Ok(Some((code.clone(), vars.clone())));
        }
        let pair = |code, vars| match (get(code), get(vars)) {
            (None, None) => Ok(None),
            (Some(c), Some(v)) if !c.as_os_str().is_empty() && !v.as_os_str().is_empty() => {
                Ok(Some((c, v)))
            }
            _ => bail!("supply both {code} and {vars}"),
        };
        if matches!(self.arch, Architecture::Aarch64)
            && let Some(arm) = pair("WASMOS_ARM_OVMF_CODE", "WASMOS_ARM_OVMF_VARS")?
        {
            return Ok(Some(arm));
        }
        pair("WASMOS_OVMF_CODE", "WASMOS_OVMF_VARS")
    }

    fn firmware(&self) -> Result<(PathBuf, PathBuf)> {
        if let Some(pair) = self.local_firmware(|name| std::env::var_os(name).map(PathBuf::from))? {
            return Ok(pair);
        }
        self.cached_firmware()
    }

    fn cached_firmware(&self) -> Result<(PathBuf, PathBuf)> {
        let root = self
            .ovmf_cache
            .clone()
            .or_else(dirs::cache_dir)
            .context("no user cache directory, supply --ovmf-cache or local firmware")?
            .join("wasmos/ovmf");
        fs::create_dir_all(&root)
            .with_context(|| format!("creating firmware cache {}", root.display()))?;
        // ovmf-prebuilt replaces its directory on refresh. Isolate releases
        // and serialize downloads across concurrent runner processes.
        let lock = fs::File::options()
            .create(true)
            .append(true)
            .open(root.join("fetch.lock"))?;
        lock.lock()?;
        let ovmf = Prebuilt::fetch(Source::LATEST, root.join(Source::LATEST.tag))
            .context("failed to fetch UEFI firmware (or supply --ovmf-code and --ovmf-vars)")?;
        let arch = self.arch.firmware();
        Ok((
            ovmf.get_file(arch, FileType::Code),
            ovmf.get_file(arch, FileType::Vars),
        ))
    }
}

impl Launch<'_> {
    fn verify(&self, code: Option<i32>, drive: &Path) -> Result<()> {
        self.options.arch.outcome(code)?;
        if let Some(ready) = &self.expected_ready {
            check_completion(
                BufReader::new(fs::File::open(drive.join("serial.log"))?),
                ready,
            )?;
        }
        Ok(())
    }

    /// Copy the selected image to the removable-media boot path for this guest.
    fn boot_drive(&self) -> Result<TempDir> {
        let kernel = self.image;
        let dir = tempfile::Builder::new().prefix("kernel").tempdir()?;
        let efi_boot = dir.path().join("disk").join("EFI").join("BOOT");
        fs::create_dir_all(&efi_boot)?;
        fs::copy(kernel, efi_boot.join(self.options.arch.boot_file()))
            .with_context(|| format!("failed to copy UEFI image {}", kernel.display()))?;
        Ok(dir)
    }

    fn qemu_command(&self, code: &Path, vars: &Path, drive: &Path) -> Command {
        let options = self.options;
        let mut qemu = Command::new(
            options
                .qemu
                .as_deref()
                .unwrap_or(Path::new(options.arch.qemu())),
        );
        qemu.args(["-nodefaults", "-display", "none", "-no-reboot"]);
        if self.expected_ready.is_some() {
            // Keep the completion log outside the FAT directory exposed to the guest.
            qemu.arg("-chardev").arg(format!(
                "stdio,id=console,logfile={}",
                drive_path(&drive.join("serial.log"))
            ));
            qemu.args(["-serial", "chardev:console"]);
        } else {
            qemu.args(["-serial", "stdio"]);
        }
        let (cpu, memory) = match options.arch {
            Architecture::X86_64 => (None, 128),
            Architecture::Aarch64 => (Some("cortex-a72"), 512),
        };
        qemu.arg("-smp").arg(self.cpus.to_string());
        qemu.arg("-machine").arg(&self.machine);
        if let Some(cpu) = options.cpu.as_deref().or(cpu) {
            qemu.arg("-cpu").arg(cpu);
        }
        qemu.arg("-m")
            .arg(options.memory.map_or(memory, NonZeroU32::get).to_string());
        // AAVMF needs writable variables during boot. A snapshot lets it
        // update them without modifying the firmware template on disk.
        let vars_mode = match options.arch {
            Architecture::X86_64 => "readonly=on",
            Architecture::Aarch64 => "snapshot=on",
        };
        for (path, mode) in [(code, "readonly=on"), (vars, vars_mode)] {
            qemu.arg("-drive").arg(format!(
                "if=pflash,format=raw,{mode},file={}",
                drive_path(path)
            ));
        }
        // Keep the wasmos Arm boot disk in slot one and preserve the
        // existing device order for external kernels.
        let add_devices = |qemu: &mut Command| {
            if !options.no_virtio_rng {
                for _ in 0..options.virtio_rng_count {
                    qemu.args(["-device", "virtio-rng-pci,disable-legacy=on"]);
                }
            }
            for _ in 0..options.edu {
                qemu.args(["-device", "edu"]);
            }
        };
        if !self.disk_first {
            add_devices(&mut qemu);
        }
        let disk = format!("format=raw,file=fat:rw:{}", drive_path(&drive.join("disk")));
        match options.arch {
            Architecture::X86_64 => {
                qemu.arg("-device")
                    .arg(format!("isa-debug-exit,iobase={PORT:#x},iosize=0x04"));
                qemu.arg("-drive").arg(disk);
            }
            Architecture::Aarch64 => {
                // The virt board has no IDE controller.
                qemu.arg("-drive").arg(format!("if=none,id=boot,{disk}"));
                qemu.args(["-device", "virtio-blk-pci,drive=boot"]);
                if self.disk_first {
                    add_devices(&mut qemu);
                }
            }
        }
        qemu
    }
}

// QEMU treats commas as option separators even within a single argument.
fn drive_path(path: &Path) -> String {
    path.display().to_string().replace(',', ",,")
}

/// Waits for `child` to exit, killing it if it is still running after `timeout`.
fn wait_with_timeout(child: &mut Child, timeout: Option<Duration>) -> Result<ExitStatus> {
    let Some(timeout) = timeout else {
        return Ok(child.wait()?);
    };

    match child.wait_timeout(timeout)? {
        Some(status) => Ok(status),
        None => {
            child.kill()?;
            child.wait()?;
            bail!("kernel timed out after {}s", timeout.as_secs())
        }
    }
}

#[cfg(test)]
mod tests;
