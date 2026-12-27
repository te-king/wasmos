#!/usr/bin/env bash
# Inject startup faults in a scratch kernel. Keep the real runner, normal
# kernel builds and the checkout free of test-only switches.
set -euo pipefail
cd "$(dirname "$0")/.."
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
cp -R .cargo Cargo.toml Cargo.lock rust-toolchain.toml build.rs src crates drivers "$scratch/"
arch=crates/kernel/src/arch/x86_64
log="$scratch/boot.log"

boot() {
    (cd "$scratch" && cargo build --locked -p kernel --features qemu-exit \
        --target x86_64-unknown-uefi --target-dir target) || return 1
    cargo run --locked -- --cpus 4 --kernel "$scratch/target/x86_64-unknown-uefi/debug/kernel.efi" \
        2>&1 | tee "$log"
}

# CPU 2 has no guest. Successful execution on CPUs 0 and 1 used to hide
# its failure after the trampoline released the shared handoff.
stall() {
    local position=$1 phase=$2
    sed "/\.arrived }\.store(true, Ordering::Release)/$position\
        if id.index() == 2 { loop { core::hint::spin_loop() } }" \
        "$arch/trampoline.rs" > "$scratch/$arch/trampoline.rs"
    if boot; then
        echo "boot succeeded with CPU 2 stalled during $phase" >&2
        exit 1
    fi
    grep -F 'kernel reported failure' "$log"
    grep -E "cpu 2: apic [0-9]+ $phase timed out" "$log"
    test "$(grep -c '^Hello, world!' "$log")" = 0
}

# sed inserts before (i) or after (a) the arrival store.
stall i 'trampoline arrival'
stall a 'mailbox worker'

# Simulate a disabled first AP in the firmware list. The first healthy
# AP must run the second guest even though its logical index is 2.
cp "$arch/trampoline.rs" "$scratch/$arch/"
sed 's/is_enabled: info.is_enabled(),/is_enabled: info.is_enabled() \&\& info.processor_id != 1,/' \
    "$arch/smp.rs" > "$scratch/$arch/smp.rs"
boot
test "$(grep -c '^cpu 1: online' "$log")" = 0
grep -F 'cpu 2: online' "$log"
grep -F 'cpu 3: online' "$log"
test "$(grep -c '^Slept for 5 ticks' "$log")" = 2
