use super::*;
use clap::{CommandFactory, FromArgMatches, error::ErrorKind};

// Ignore the developer's firmware paths and timeout without changing the
// process environment shared with other tests.
fn parse(args: &[&str]) -> Result<Options, clap::Error> {
    let matches = Options::command()
        .mut_args(|arg| arg.env(None::<&str>))
        .try_get_matches_from(["wasmos"].into_iter().chain(args.iter().copied()))?;
    Options::from_arg_matches(&matches)
}

fn command(options: &Options) -> Command {
    options.qemu_command(
        Path::new("firmware dir/code,1.fd"),
        Path::new("vars.fd"),
        Path::new("boot dir"),
    )
}

fn has_arg(command: &Command, flag: &str, value: &str) -> bool {
    let args: Vec<_> = command.get_args().collect();
    args.windows(2)
        .any(|pair| pair[0] == flag && pair[1] == value)
}

#[test]
fn defaults_boot_the_bundled_pc_kernel() {
    let options = parse(&[]).unwrap();
    assert_eq!(options.timeout, 60);
    assert_eq!(options.arch.firmware(), Arch::X64);
    let drive = options.boot_drive().unwrap();
    assert!(drive.path().join("EFI/BOOT/BOOTX64.EFI").is_file());
    let qemu = command(&options);
    assert_eq!(qemu.get_program(), "qemu-system-x86_64");
    assert!(has_arg(&qemu, "-smp", "4"));
    assert!(has_arg(&qemu, "-machine", "pc"));
    assert!(has_arg(&qemu, "-m", "128"));
    assert!(has_arg(
        &qemu,
        "-device",
        "isa-debug-exit,iobase=0xf4,iosize=0x04"
    ));
    assert!(has_arg(
        &qemu,
        "-device",
        "virtio-rng-pci,disable-legacy=on"
    ));
    assert!(has_arg(&qemu, "-drive", "format=raw,file=fat:rw:boot dir"));
    assert!(qemu.get_args().any(|arg| arg == "-no-reboot"));
}

#[test]
fn arm_uses_its_own_firmware_loader_and_disk() {
    let image = tempfile::NamedTempFile::new().unwrap();
    fs::write(image.path(), b"test image").unwrap();
    let options = parse(&[
        "--arch",
        "aarch64",
        "--kernel",
        image.path().to_str().unwrap(),
    ])
    .unwrap();
    assert_eq!(options.arch.firmware(), Arch::Aarch64);
    let drive = options.boot_drive().unwrap();
    assert_eq!(
        fs::read(drive.path().join("EFI/BOOT/BOOTAA64.EFI")).unwrap(),
        b"test image"
    );
    let qemu = command(&options);
    assert_eq!(qemu.get_program(), "qemu-system-aarch64");
    assert!(has_arg(&qemu, "-machine", "virt"));
    assert!(has_arg(&qemu, "-cpu", "cortex-a72"));
    assert!(has_arg(&qemu, "-m", "512"));
    assert!(has_arg(
        &qemu,
        "-drive",
        "if=pflash,format=raw,readonly=on,file=firmware dir/code,,1.fd"
    ));
    assert!(has_arg(
        &qemu,
        "-drive",
        "if=pflash,format=raw,snapshot=on,file=vars.fd"
    ));
    assert!(has_arg(
        &qemu,
        "-drive",
        "if=none,id=boot,format=raw,file=fat:rw:boot dir"
    ));
    assert!(has_arg(&qemu, "-device", "virtio-blk-pci,drive=boot"));
    assert!(
        !qemu
            .get_args()
            .any(|arg| arg.to_string_lossy().contains("isa-debug-exit"))
    );
}

#[test]
fn overrides_keep_each_argument_intact() {
    let options = parse(&[
        "--cpus",
        "2",
        "--memory",
        "256",
        "--machine",
        "q35",
        "--cpu",
        "max",
        "--timeout",
        "0",
        "--ovmf-code",
        "code path",
        "--ovmf-vars",
        "vars path",
        "--qemu",
        "custom qemu",
        "--kernel",
        "guest.efi",
        "--no-virtio-rng",
    ])
    .unwrap();
    assert_eq!(options.timeout, 0);
    assert_eq!(
        options.firmware().unwrap(),
        ("code path".into(), "vars path".into())
    );
    let qemu = command(&options);
    assert_eq!(qemu.get_program(), "custom qemu");
    assert!(has_arg(&qemu, "-smp", "2"));
    assert!(has_arg(&qemu, "-m", "256"));
    assert!(has_arg(&qemu, "-machine", "q35"));
    assert!(has_arg(&qemu, "-cpu", "max"));
    assert!(
        !qemu
            .get_args()
            .any(|arg| arg.to_string_lossy().contains("virtio-rng"))
    );
}

#[test]
fn invalid_combinations_are_rejected_before_launch() {
    for args in [
        ["--arch", "aarch64"],
        ["--ovmf-code", "code.fd"],
        ["--ovmf-vars", "vars.fd"],
    ] {
        assert_eq!(
            parse(&args).unwrap_err().kind(),
            ErrorKind::MissingRequiredArgument
        );
    }
    for args in [
        ["--arch", "unknown"],
        ["--cpus", "0"],
        ["--memory", "0"],
        ["--timeout", "forever"],
        ["--cpu", ""],
        ["--machine", ""],
    ] {
        assert!(parse(&args).is_err(), "{args:?}");
    }
}

#[test]
fn only_pc_guests_use_isa_debug_exit() {
    let pc = Architecture::X86_64;
    let arm = Architecture::Aarch64;
    assert!(pc.outcome(Some(33)).is_ok());
    assert!(pc.outcome(Some(0)).is_err());
    assert!(arm.outcome(Some(0)).is_ok());
    assert!(arm.outcome(Some(33)).is_err());
    for arch in [pc, arm] {
        assert!(arch.outcome(Some(35)).is_err());
        assert!(arch.outcome(None).is_err());
    }
}
