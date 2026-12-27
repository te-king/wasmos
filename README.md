# wasmos

wasmos is an experimental UEFI kernel that runs WebAssembly applications.
Cargo builds x86_64 and AArch64 kernels with the same guest shell. The runner
stages a temporary UEFI boot drive, then starts QEMU with serial output on the terminal.

## Run the kernel

Install Rust with rustup and put `qemu-system-x86_64` or `qemu-system-aarch64`
on your path. Cargo uses the pinned nightly and targets in
`rust-toolchain.toml`. The first boot downloads
and verifies the firmware unless you supply local images.

```sh
cargo run
cargo run -- --arch aarch64
cargo run -- --help
cargo run -- --cpus 1
cargo run --release -- --machine q35 --cpu max --cpus 2 --memory 256
cargo run --no-default-features -- --cpus 1 --no-virtio-rng
```

Put Cargo build options before `--` and runner options after it. For example,
`--no-default-features` builds the kernel without the entropy driver, while
`--no-virtio-rng` removes the emulated device. The default x86_64 kernel requires
that device at boot.

## Choose a guest

| `--arch` | QEMU defaults | Boot image |
| --- | --- | --- |
| `x86_64` (default) | `qemu-system-x86_64`, PC, 4 CPUs, 128 MiB | Bundled kernel or `--kernel PATH` |
| `aarch64` | `qemu-system-aarch64`, virt, Cortex-A72, 1 CPU, 512 MiB | Bundled kernel or `--kernel PATH` |

The AArch64 kernel targets QEMU `virt` with GICv2 and one CPU. After leaving
UEFI boot services it uses the PL011 serial port and the Arm virtual timer.
The Embassy executor runs the same Wasm shell as on x86_64. You should see
`Hello, world!`, the timer ticks and `Slept for 5 ticks` before shutdown.

This port uses the board's fixed device addresses and firmware mappings.
It handles pending timer interrupts between executor polls, so long polls
can delay ticks. Other boards, exception vectors, secondary CPUs and PCI
drivers (including virtio-rng) are not supported yet. The firmware uses
a virtio disk for boot and a temporary snapshot for firmware variables.

To boot your own AArch64 UEFI executable, supply `--kernel`. External images
retain the four-CPU default and can override the machine and CPU count.

```sh
cargo run -- --arch aarch64 --kernel ./guest.efi --cpus 2 --memory 1024
```

On x86_64, the runner requires an explicit success signal through
`isa-debug-exit`, including for a replacement kernel. On AArch64, QEMU
must exit with status zero. For the bundled kernel the runner also checks
the final serial message, since a reset can return zero.

## Configure a run

Use `--qemu PATH` to override the executable. Use `--ovmf-code PATH` and
`--ovmf-vars PATH` together for local firmware matching the guest architecture.
The timeout defaults to 60 seconds. Set `--timeout 0` to disable it.

The runner also reads `WASMOS_OVMF_CODE`, `WASMOS_OVMF_VARS` and `WASMOS_TIMEOUT`.
Command-line options take precedence over the corresponding environment variables.
