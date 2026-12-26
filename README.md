# wasmos

wasmos is an experimental UEFI kernel that runs WebAssembly applications.
The host runner builds the x86_64 kernel and its guest shell, stages a temporary
UEFI boot drive, then starts QEMU with serial output on the terminal.

## Run the kernel

Install Rust with rustup and put `qemu-system-x86_64` on your path. Cargo uses
the pinned nightly and targets in `rust-toolchain.toml`. The first boot downloads
and verifies the firmware unless you supply local images.

```sh
cargo run
cargo run -- --help
cargo run -- --cpus 1
cargo run --release -- --machine q35 --cpu max --cpus 2 --memory 256
cargo run --no-default-features -- --cpus 1 --no-virtio-rng
```

Put Cargo build options before `--` and runner options after it. For example,
`--no-default-features` builds the kernel without the entropy driver, while
`--no-virtio-rng` removes the emulated device. The default kernel requires that
device at boot.

## Choose a guest

| `--arch` | QEMU defaults | Boot image |
| --- | --- | --- |
| `x86_64` (default) | `qemu-system-x86_64`, PC, 4 CPUs, 128 MiB | Bundled kernel or `--kernel PATH` |
| `aarch64` | `qemu-system-aarch64`, virt, Cortex-A72, 4 CPUs, 512 MiB | Supply `--kernel PATH` |

The wasmos kernel currently targets x86_64 only. To boot an external AArch64
UEFI executable, install `qemu-system-aarch64` and run

```sh
cargo run -- --arch aarch64 --kernel ./guest.efi --cpus 2 --memory 1024
```

The runner selects the matching firmware and default boot filename. On ARM it
uses a virtio block device and a temporary snapshot for firmware variables.
Cargo still builds the bundled x86_64 artifact when building the runner.

On x86_64, the runner requires an explicit success signal through
`isa-debug-exit`, including for a replacement kernel. A reset or shutdown
without that signal fails the run. On AArch64, success means QEMU exited with
status zero. This alone cannot confirm the guest completed its work.

## Configure a run

Use `--qemu PATH` to override the executable. Use `--ovmf-code PATH` and
`--ovmf-vars PATH` together for local firmware matching the guest architecture.
The timeout defaults to 60 seconds. Set `--timeout 0` to disable it.

The runner also reads `WASMOS_OVMF_CODE`, `WASMOS_OVMF_VARS` and `WASMOS_TIMEOUT`.
Command-line options take precedence over the corresponding environment variables.
