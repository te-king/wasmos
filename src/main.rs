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
    /// Arm virt board. The bundled kernel supports up to eight CPUs and GICv2.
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

/// Boot wasmos or a supplied UEFI image in QEMU.
#[derive(Debug, Parser)]
#[command(version)]
struct Options {
    /// Guest architecture.
    #[arg(long, value_enum, default_value = "x86_64")]
    arch: Architecture,

    /// UEFI executable to boot. x86_64 images must signal success via ISA debug-exit.
    #[arg(long, value_name = "EFI")]
    kernel: Option<PathBuf>,

    /// Virtual CPUs (bundled AArch64 defaults to one and accepts 1–8, others default to four).
    #[arg(long)]
    cpus: Option<NonZeroU16>,

    /// Guest RAM in MiB (defaults to 128 on x86_64 and 512 on aarch64).
    #[arg(long, value_name = "MIB")]
    memory: Option<NonZeroU32>,

    /// QEMU CPU model (defaults to QEMU's choice on x86_64 and cortex-a72 on aarch64).
    #[arg(long, value_name = "MODEL", value_parser = NonEmptyStringValueParser::new())]
    cpu: Option<String>,

    /// QEMU machine type (defaults to pc on x86_64 and virt on aarch64).
    #[arg(long, value_name = "TYPE", value_parser = NonEmptyStringValueParser::new())]
    machine: Option<String>,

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

    /// Local UEFI firmware code image. Supply both images to skip the download.
    #[arg(
        long,
        env = "WASMOS_OVMF_CODE",
        requires = "ovmf_vars",
        value_name = "PATH"
    )]
    ovmf_code: Option<PathBuf>,

    /// Local UEFI firmware variable store.
    #[arg(
        long,
        env = "WASMOS_OVMF_VARS",
        requires = "ovmf_code",
        value_name = "PATH"
    )]
    ovmf_vars: Option<PathBuf>,
}

fn main() -> Result<()> {
    let options = Options::parse();
    options.validate()?;
    let drive = options.boot_drive()?;
    let (code, vars) = options.firmware()?;
    let mut command = options.qemu_command(&code, &vars, drive.path());
    let mut qemu = command.spawn().with_context(|| {
        format!(
            "failed to launch {}",
            Path::new(command.get_program()).display()
        )
    })?;
    let timeout = (options.timeout != 0).then(|| Duration::from_secs(options.timeout));
    let status = wait_with_timeout(&mut qemu, timeout)?;
    options.arch.outcome(status.code())?;
    if options.kernel.is_none() {
        check_completion(
            BufReader::new(fs::File::open(drive.path().join("serial.log"))?),
            options.cpu_count(),
        )?;
    }
    drive.close()?;
    Ok(())
}

// Require one complete, final record. Compare against the canonical encoding
// instead of accepting partial fields, repeated IDs or unknown versions.
fn check_completion(serial: impl BufRead, cpus: u16) -> Result<()> {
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
            None => bail!("bundled kernel did not report a boot result"),
        }
    }
    let ready: Vec<_> = (0..cpus).collect();
    let expected = Success {
        ready: &ready,
        remote: (cpus > 1).then_some(1),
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
    // The x86 TTY emits CRLF, while the Arm UART writes LF.
    if line.strip_suffix(b"\r").unwrap_or(line) != expected.as_bytes() {
        bail!("invalid kernel boot result for {cpus} requested CPU(s)");
    }
    Ok(())
}

impl Options {
    fn cpu_count(&self) -> u16 {
        self.cpus
            .map_or(if self.bundled_arm() { 1 } else { 4 }, NonZeroU16::get)
    }

    fn bundled_arm(&self) -> bool {
        matches!(self.arch, Architecture::Aarch64) && self.kernel.is_none()
    }

    fn validate(&self) -> Result<()> {
        if self.bundled_arm()
            && (self.cpus.is_some_and(|n| n.get() > 8)
                || !matches!(
                    self.machine.as_deref(),
                    None | Some("virt" | "virt,gic-version=2")
                ))
        {
            bail!("the bundled AArch64 kernel requires --machine virt and 1 to 8 CPUs");
        }
        Ok(())
    }

    /// Copy the selected image to the removable-media boot path for this guest.
    fn boot_drive(&self) -> Result<TempDir> {
        let kernel = self.kernel.as_deref().unwrap_or_else(|| self.arch.kernel());
        let dir = tempfile::Builder::new().prefix("kernel").tempdir()?;
        let efi_boot = dir.path().join("disk").join("EFI").join("BOOT");
        fs::create_dir_all(&efi_boot)?;
        fs::copy(kernel, efi_boot.join(self.arch.boot_file()))
            .with_context(|| format!("failed to copy UEFI image {}", kernel.display()))?;
        Ok(dir)
    }

    fn firmware(&self) -> Result<(PathBuf, PathBuf)> {
        if let (Some(code), Some(vars)) = (&self.ovmf_code, &self.ovmf_vars) {
            return Ok((code.clone(), vars.clone()));
        }
        let ovmf = Prebuilt::fetch(
            Source::LATEST,
            concat!(env!("CARGO_MANIFEST_DIR"), "/target/ovmf"),
        )
        .context("failed to fetch UEFI firmware (or supply --ovmf-code and --ovmf-vars)")?;
        let arch = self.arch.firmware();
        Ok((
            ovmf.get_file(arch, FileType::Code),
            ovmf.get_file(arch, FileType::Vars),
        ))
    }

    fn qemu_command(&self, code: &Path, vars: &Path, drive: &Path) -> Command {
        let mut qemu = Command::new(self.qemu.as_deref().unwrap_or(Path::new(self.arch.qemu())));
        qemu.args(["-nodefaults", "-display", "none", "-no-reboot"]);
        if self.kernel.is_none() {
            // Keep the completion log outside the FAT directory exposed to the guest.
            qemu.arg("-chardev").arg(format!(
                "stdio,id=console,logfile={}",
                drive_path(&drive.join("serial.log"))
            ));
            qemu.args(["-serial", "chardev:console"]);
        } else {
            qemu.args(["-serial", "stdio"]);
        }
        let (machine, cpu, memory) = match self.arch {
            Architecture::X86_64 => (self.machine.as_deref().unwrap_or("pc"), None, 128),
            Architecture::Aarch64 if self.bundled_arm() => {
                ("virt,gic-version=2", Some("cortex-a72"), 512)
            }
            Architecture::Aarch64 => (
                self.machine.as_deref().unwrap_or("virt"),
                Some("cortex-a72"),
                512,
            ),
        };
        qemu.arg("-smp").arg(self.cpu_count().to_string());
        qemu.arg("-machine").arg(machine);
        if let Some(cpu) = self.cpu.as_deref().or(cpu) {
            qemu.arg("-cpu").arg(cpu);
        }
        qemu.arg("-m")
            .arg(self.memory.map_or(memory, NonZeroU32::get).to_string());
        // AAVMF needs writable variables during boot. A snapshot lets it
        // update them without modifying the firmware template on disk.
        let vars_mode = match self.arch {
            Architecture::X86_64 => "readonly=on",
            Architecture::Aarch64 => "snapshot=on",
        };
        for (path, mode) in [(code, "readonly=on"), (vars, vars_mode)] {
            qemu.arg("-drive").arg(format!(
                "if=pflash,format=raw,{mode},file={}",
                drive_path(path)
            ));
        }
        // Keep the bundled Arm boot disk in slot one and preserve the
        // existing device order for external kernels.
        let add_devices = |qemu: &mut Command| {
            if !self.no_virtio_rng {
                qemu.args(["-device", "virtio-rng-pci,disable-legacy=on"]);
            }
            for _ in 0..self.edu {
                qemu.args(["-device", "edu"]);
            }
        };
        if !self.bundled_arm() {
            add_devices(&mut qemu);
        }
        let disk = format!("format=raw,file=fat:rw:{}", drive_path(&drive.join("disk")));
        match self.arch {
            Architecture::X86_64 => {
                qemu.arg("-device")
                    .arg(format!("isa-debug-exit,iobase={PORT:#x},iosize=0x04"));
                qemu.arg("-drive").arg(disk);
            }
            Architecture::Aarch64 => {
                // The virt board has no IDE controller.
                qemu.arg("-drive").arg(format!("if=none,id=boot,{disk}"));
                qemu.args(["-device", "virtio-blk-pci,drive=boot"]);
                if self.bundled_arm() {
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
