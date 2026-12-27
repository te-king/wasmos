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
    check_machine(&drive.path().join("disk/EFI/BOOT/BOOTX64.EFI"), 0x8664);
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
    assert!(has_arg(
        &qemu,
        "-drive",
        "format=raw,file=fat:rw:boot dir/disk"
    ));
    assert!(qemu.get_args().any(|arg| arg == "-no-reboot"));
}

// Verify the PE machine field, since Cargo builds two artifacts from one package.
fn check_machine(path: &Path, expected: u16) {
    let image = fs::read(path).unwrap();
    let pe = u32::from_le_bytes(image[0x3c..0x40].try_into().unwrap()) as usize;
    assert_eq!(&image[pe..pe + 4], b"PE\0\0");
    assert_eq!(&image[pe + 4..pe + 6], &expected.to_le_bytes());
}

#[test]
fn native_arm_boots_the_matching_kernel_on_virt() {
    let options = parse(&["--arch", "aarch64"]).unwrap();
    options.validate().unwrap();
    let drive = options.boot_drive().unwrap();
    check_machine(&drive.path().join("disk/EFI/BOOT/BOOTAA64.EFI"), 0xaa64);
    let qemu = command(&options);
    assert!(has_arg(&qemu, "-smp", "1"));
    assert!(has_arg(&qemu, "-machine", "virt,gic-version=2"));
    assert!(has_arg(&qemu, "-serial", "chardev:console"));
    assert!(has_arg(
        &qemu,
        "-chardev",
        "stdio,id=console,logfile=boot dir/serial.log"
    ));
    assert!(has_arg(
        &qemu,
        "-device",
        "virtio-rng-pci,disable-legacy=on"
    ));
}

#[test]
fn native_arm_rejects_unsupported_hardware() {
    for [flag, value] in [
        ["--cpus", "9"],
        ["--machine", "virt,gic-version=3"],
        ["--machine", "raspi3b"],
    ] {
        let options = parse(&["--arch", "aarch64", flag, value]).unwrap();
        assert!(options.validate().is_err());
    }
    parse(&["--arch", "aarch64", "--no-virtio-rng"])
        .unwrap()
        .validate()
        .unwrap();
}

#[test]
fn arm_shutdown_requires_completion() {
    assert!(check_completion(b"", 1).is_err());
    assert!(check_completion(b"Hello, world!\nKernel panic\n", 1).is_err());
    assert!(
        check_completion(
            b"cpu 0: online (aarch64)\nwasmos: kernel completed\nKernel panic\n",
            1
        )
        .is_err()
    );
    let single = b"\xff\ncpu 0: online (aarch64)\nwasmos: kernel completed\n";
    check_completion(single, 1).unwrap();
    assert!(check_completion(single, 2).is_err());
}

#[test]
fn arm_smp_requires_all_requested_processors() {
    for count in ["2", "4", "8"] {
        let options = parse(&["--arch", "aarch64", "--cpus", count]).unwrap();
        options.validate().unwrap();
        assert!(has_arg(&command(&options), "-smp", count));
    }
    let two = b"cpu 0: online (aarch64)\ncpu 1: online (aarch64)\nwasmos: kernel completed\n";
    check_completion(two, 2).unwrap();
    let duplicate = b"cpu 0: online (aarch64)\ncpu 0: online (aarch64)\nwasmos: kernel completed\n";
    assert!(check_completion(duplicate, 2).is_err());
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
    options.validate().unwrap();
    assert_eq!(options.arch.firmware(), Arch::Aarch64);
    let drive = options.boot_drive().unwrap();
    assert_eq!(
        fs::read(drive.path().join("disk/EFI/BOOT/BOOTAA64.EFI")).unwrap(),
        b"test image"
    );
    let qemu = command(&options);
    assert_eq!(qemu.get_program(), "qemu-system-aarch64");
    assert!(has_arg(&qemu, "-machine", "virt"));
    assert!(has_arg(&qemu, "-smp", "4"));
    assert!(has_arg(&qemu, "-serial", "stdio"));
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
        "if=none,id=boot,format=raw,file=fat:rw:boot dir/disk"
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
    for args in [["--ovmf-code", "code.fd"], ["--ovmf-vars", "vars.fd"]] {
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

#[test]
fn choose_pci_devices_independently_of_kernel_features() {
    let options = parse(&["--edu", "--edu", "--no-virtio-rng"]).unwrap();
    options.validate().unwrap();
    let qemu = command(&options);
    let args: Vec<_> = qemu.get_args().collect();
    assert_eq!(
        args.windows(2)
            .filter(|pair| pair[0] == "-device" && pair[1] == "edu")
            .count(),
        2
    );
    assert!(!has_arg(
        &qemu,
        "-device",
        "virtio-rng-pci,disable-legacy=on"
    ));
    assert!(!has_arg(&command(&parse(&[]).unwrap()), "-device", "edu"));
    let arm = parse(&["--arch", "aarch64", "--edu", "--no-virtio-rng"]).unwrap();
    arm.validate().unwrap();
    let qemu = command(&arm);
    assert!(has_arg(&qemu, "-device", "edu"));
    assert!(!has_arg(
        &qemu,
        "-device",
        "virtio-rng-pci,disable-legacy=on"
    ));
}
