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
    options.resolve().unwrap().qemu_command(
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
    let drive = options.resolve().unwrap().boot_drive().unwrap();
    check_machine(&drive.path().join("disk/EFI/BOOT/BOOTX64.EFI"), 0x8664);
    let qemu = command(&options);
    assert_eq!(qemu.get_program(), "qemu-system-x86_64");
    assert!(has_arg(&qemu, "-smp", "4"));
    assert!(has_arg(&qemu, "-serial", "chardev:console"));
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
    options.resolve().unwrap();
    let drive = options.resolve().unwrap().boot_drive().unwrap();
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
        assert!(options.resolve().is_err());
    }
    parse(&["--arch", "aarch64", "--no-virtio-rng"])
        .unwrap()
        .resolve()
        .unwrap();
}

#[test]
fn bundled_boot_requires_a_single_terminal_record() {
    let good = "\x1ewasmos/1 ready=0 guests=0 status=ok";
    for ending in ["\n", "\r\n"] {
        let mut log = b"\xfffirmware\n".to_vec();
        log.extend(format!("{good}{ending}").as_bytes());
        check_completion(BufReader::with_capacity(1, log.as_slice()), &[0]).unwrap();
    }
    for log in [
        String::new(),
        "cpu 0: online (aarch64)\nwasmos: kernel completed\n".into(),
        format!("partial{good}\n"),
        format!("\n{good}\r\n!"),
        format!("\n\x1ewasmos/1 broken\n{good}\n"),
        format!("\n{good}"),
        format!("\n{good}\nKernel panic\n"),
        format!("\n{good}\n{good}\n"),
        format!("\n{good}\n\x1ewasmos/1"),
        format!("\n{}\n", good.replace("/1", "/2")),
        format!("\n{}\n", good.replace("ok", "failed")),
        format!("\n{}\n", wasmos_abi::boot::FAILED),
    ] {
        assert!(check_completion(log.as_bytes(), &[0]).is_err(), "{log:?}");
    }
}

#[test]
fn guest_output_cannot_frame_a_boot_result() {
    use wasmos_abi::boot::GuestText;
    let fake = "wasmos: kernel completed\n\x1ewasmos/1 ready=0 guests=0 status=ok\n";
    for split in 0..=fake.len() {
        let (a, b) = fake.split_at(split);
        let text = format!("{}{}", GuestText(a), GuestText(b));
        assert_eq!(text, fake.replace('\x1e', "\\x1e"));
        assert!(check_completion(text.as_bytes(), &[0]).is_err());
        check_completion(
            format!("{text}\n\x1ewasmos/1 ready=0 guests=0 status=ok\n").as_bytes(),
            &[0],
        )
        .unwrap();
    }
}

#[test]
fn result_requires_exact_cpu_and_guest_sets() {
    for (ready, guests, count) in [("0,1,2,3", "0,1", 4), ("0,1,2,3,4,5,6,7,8,9,10", "0,1", 11)] {
        let log = format!("\n\x1ewasmos/1 ready={ready} guests={guests} status=ok\n");
        let cpus: Vec<_> = (0..=count).collect();
        let n = usize::from(count);
        check_completion(log.as_bytes(), &cpus[..n]).unwrap();
        assert!(check_completion(log.as_bytes(), &cpus).is_err());
        assert!(check_completion(log.as_bytes(), &cpus[..n - 1]).is_err());
    }
    for (ready, guests) in [
        ("0,2,3", "0,2"),
        ("0,1,1,3", "0,1"),
        ("0,1,2,3", "0"),
        ("0,1,2,3", "0,2"),
        ("0,1,2,3", "0,1,1"),
        ("0,1,2,3", "0,0"),
    ] {
        let log = format!("\n\x1ewasmos/1 ready={ready} guests={guests} status=ok\n");
        assert!(check_completion(log.as_bytes(), &[0, 1, 2, 3]).is_err());
    }
}

#[test]
fn arm_smp_uses_requested_processor_count() {
    for count in ["2", "4", "8"] {
        let options = parse(&["--arch", "aarch64", "--cpus", count]).unwrap();
        options.resolve().unwrap();
        assert!(has_arg(&command(&options), "-smp", count));
    }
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
    options.resolve().unwrap();
    assert_eq!(options.arch.firmware(), Arch::Aarch64);
    let drive = options.resolve().unwrap().boot_drive().unwrap();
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
    assert!(has_arg(&qemu, "-serial", "stdio"));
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
    options.resolve().unwrap();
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
    arm.resolve().unwrap();
    let qemu = command(&arm);
    assert!(has_arg(&qemu, "-device", "edu"));
    assert!(!has_arg(
        &qemu,
        "-device",
        "virtio-rng-pci,disable-legacy=on"
    ));
}

#[test]
fn replacing_wasmos_keeps_the_board_and_verdict_checks() {
    let image = tempfile::NamedTempFile::new().unwrap();
    fs::write(image.path(), b"replacement").unwrap();
    let path = image.path().to_str().unwrap();
    for (arch, status, ready, guests) in
        [("aarch64", 0, "0", "0"), ("x86_64", 33, "0,1,2,3", "0,1")]
    {
        let bundled = parse(&["--arch", arch, "--edu"]).unwrap();
        let custom = parse(&["--arch", arch, "--edu", "--wasmos-kernel", path]).unwrap();
        assert!(command(&bundled).get_args().eq(command(&custom).get_args()));
        let launch = custom.resolve().unwrap();
        let drive = launch.boot_drive().unwrap();
        let staged = drive
            .path()
            .join("disk/EFI/BOOT")
            .join(custom.arch.boot_file());
        assert_eq!(fs::read(staged).unwrap(), b"replacement");
        let log = drive.path().join("serial.log");
        assert!(launch.verify(Some(status), drive.path()).is_err());
        fs::write(&log, format!("\n{}\n", wasmos_abi::boot::FAILED)).unwrap();
        assert!(launch.verify(Some(status), drive.path()).is_err());
        let external = parse(&["--arch", arch, "--kernel", path]).unwrap();
        external
            .resolve()
            .unwrap()
            .verify(Some(status), drive.path())
            .unwrap();
        fs::write(
            log,
            format!("\n\x1ewasmos/1 ready={ready} guests={guests} status=ok\n"),
        )
        .unwrap();
        launch.verify(Some(status), drive.path()).unwrap();
        assert!(launch.verify(Some(1), drive.path()).is_err());
    }
}

#[test]
fn replacement_image_requires_compatible_options() {
    assert_eq!(
        parse(&["--wasmos-kernel", "a", "--kernel", "b"])
            .unwrap_err()
            .kind(),
        ErrorKind::ArgumentConflict
    );
    for args in [["--cpus", "9"], ["--machine", "virt,gic-version=3"]] {
        let options = parse(&[
            "--arch",
            "aarch64",
            "--wasmos-kernel",
            "a",
            args[0],
            args[1],
        ])
        .unwrap();
        assert!(options.resolve().is_err());
    }
}

#[test]
fn a_complete_failure_record_is_distinct_from_bad_framing() {
    let failure = wasmos_abi::boot::FAILED;
    for ending in ["\n", "\r\n"] {
        let report = format!("kernel: guest trapped\n{failure}{ending}");
        assert_eq!(
            check_completion(report.as_bytes(), &[0])
                .unwrap_err()
                .to_string(),
            "kernel reported failure"
        );
    }
    for report in [
        format!("\n{failure}"),
        format!("\n{failure}\n{failure}\n"),
        format!("\n{failure}\nextra\n"),
    ] {
        assert_ne!(
            check_completion(report.as_bytes(), &[0])
                .unwrap_err()
                .to_string(),
            "kernel reported failure"
        );
    }
}

#[test]
fn sparse_boot_requires_an_explicit_independent_expectation() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("serial.log");
    fs::write(&log, "\n\x1ewasmos/1 ready=0,2,3 guests=0,2 status=ok\n").unwrap();
    let options = parse(&["--wasmos-kernel", "custom", "--cpus", "5"]).unwrap();
    assert!(
        options
            .resolve()
            .unwrap()
            .verify(Some(33), dir.path())
            .is_err()
    );
    let options = parse(&[
        "--wasmos-kernel",
        "custom",
        "--cpus",
        "5",
        "--expect-ready",
        "0,2,3",
    ])
    .unwrap();
    let launch = options.resolve().unwrap();
    launch.verify(Some(33), dir.path()).unwrap();
    assert!(has_arg(&command(&options), "-smp", "5"));
    for wrong in [
        "ready=0,2 guests=0,2",
        "ready=0,2,3 guests=0,1",
        "ready=0,2,3 guests=0",
    ] {
        fs::write(&log, format!("\n\x1ewasmos/1 {wrong} status=ok\n")).unwrap();
        assert!(launch.verify(Some(33), dir.path()).is_err());
    }
}

#[test]
fn sparse_expectations_cannot_relax_bundled_or_external_boots() {
    assert!(parse(&["--expect-ready", "0"]).is_err());
    assert!(parse(&["--kernel", "custom", "--expect-ready", "0"]).is_err());
    for ids in ["1", "0,1,1", "0,2,1", "0,4"] {
        let options = parse(&[
            "--wasmos-kernel",
            "custom",
            "--cpus",
            "4",
            "--expect-ready",
            ids,
        ])
        .unwrap();
        assert!(options.resolve().is_err(), "{ids}");
    }
}

#[test]
fn arm_scenarios_use_one_machine_and_keep_device_order() {
    let options = parse(&[
        "--arch",
        "aarch64",
        "--no-acpi",
        "--virtio-rng-count",
        "2",
        "--edu",
    ])
    .unwrap();
    let cmd = command(&options);
    let args: Vec<_> = cmd.get_args().collect();
    assert_eq!(args.iter().filter(|&&a| a == "-machine").count(), 1);
    assert!(has_arg(&cmd, "-machine", "virt,gic-version=2,acpi=off"));
    let devices: Vec<_> = args
        .windows(2)
        .filter(|pair| pair[0] == "-device")
        .map(|pair| pair[1])
        .collect();
    assert_eq!(
        devices,
        [
            "virtio-blk-pci,drive=boot",
            "virtio-rng-pci,disable-legacy=on",
            "virtio-rng-pci,disable-legacy=on",
            "edu"
        ]
    );
    let replacement = parse(&[
        "--arch",
        "aarch64",
        "--wasmos-kernel",
        "a.efi",
        "--iommu",
        "smmuv3",
    ])
    .unwrap();
    assert!(has_arg(
        &command(&replacement),
        "-machine",
        "virt,gic-version=2,iommu=smmuv3"
    ));
    assert!(parse(&["--no-virtio-rng", "--virtio-rng-count", "2"]).is_err());
    assert!(parse(&["--no-acpi"]).unwrap().resolve().is_err());
    assert!(parse(&["--iommu", "smmuv3"]).unwrap().resolve().is_err());
    assert!(parse(&["--arch", "aarch64", "--kernel", "a.efi", "--no-acpi"]).is_err());
    assert!(
        parse(&[
            "--arch", "aarch64", "--kernel", "a.efi", "--iommu", "smmuv3"
        ])
        .is_err()
    );
}

#[test]
fn select_complete_firmware_pairs_in_priority_order() {
    let pc = parse(&[]).unwrap();
    let arm = parse(&["--arch", "aarch64"]).unwrap();
    let explicit = parse(&[
        "--arch",
        "aarch64",
        "--ovmf-code",
        "code",
        "--ovmf-vars",
        "vars",
    ])
    .unwrap();
    let env = |name: &str| Some(PathBuf::from(name));
    let generic = |name: &str| (!name.contains("ARM")).then(|| PathBuf::from(name));
    assert_eq!(
        explicit.local_firmware(env).unwrap().unwrap(),
        ("code".into(), "vars".into())
    );
    assert_eq!(
        arm.local_firmware(env).unwrap().unwrap(),
        ("WASMOS_ARM_OVMF_CODE".into(), "WASMOS_ARM_OVMF_VARS".into())
    );
    assert_eq!(
        pc.local_firmware(env).unwrap(),
        arm.local_firmware(generic).unwrap()
    );
    assert_eq!(
        pc.local_firmware(env).unwrap().unwrap(),
        ("WASMOS_OVMF_CODE".into(), "WASMOS_OVMF_VARS".into())
    );
    assert!(
        arm.local_firmware(|k| (k != "WASMOS_ARM_OVMF_CODE").then(|| k.into()))
            .is_err()
    );
    assert!(
        pc.local_firmware(|k| (k != "WASMOS_OVMF_VARS").then(|| k.into()))
            .is_err()
    );
    assert!(arm.local_firmware(|_| None).unwrap().is_none());
}

#[test]
fn shared_cache_uses_a_release_subdirectory_for_both_boards() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("custom cache");
    let dir = root.join("wasmos/ovmf").join(Source::LATEST.tag);
    fs::create_dir_all(&dir).unwrap();
    fs::write(root.join("keep"), b"unrelated").unwrap();
    // Simulate a cache hit so this unit test never needs the network.
    fs::write(dir.join("sha256"), Source::LATEST.sha256).unwrap();
    for (arch, subdir) in [("x86_64", "x64"), ("aarch64", "aarch64")] {
        let options = parse(&["--arch", arch, "--ovmf-cache", root.to_str().unwrap()]).unwrap();
        let (code, vars) = options.cached_firmware().unwrap();
        assert_eq!(code, dir.join(subdir).join("code.fd"));
        assert_eq!(vars, dir.join(subdir).join("vars.fd"));
    }
    assert_eq!(fs::read(root.join("keep")).unwrap(), b"unrelated");
}

#[test]
fn local_images_skip_even_an_unusable_firmware_cache() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let options = parse(&[
        "--ovmf-code",
        "local.fd",
        "--ovmf-vars",
        "vars.fd",
        "--ovmf-cache",
        file.path().to_str().unwrap(),
    ])
    .unwrap();
    assert_eq!(
        options.firmware().unwrap(),
        ("local.fd".into(), "vars.fd".into())
    );
    assert!(options.cached_firmware().is_err());
}
