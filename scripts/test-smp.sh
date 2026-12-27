#!/usr/bin/env bash
# Inject startup and workload faults in a scratch kernel. Keep the real runner, normal
# kernel builds and the checkout free of test-only switches.
set -euo pipefail
cd "$(dirname "$0")/.."
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
cp -R .cargo Cargo.toml Cargo.lock rust-toolchain.toml build.rs src crates drivers "$scratch/"
arch=crates/kernel/src/arch/x86_64
log="$scratch/boot.log"

boot() {
    : > "$log"
    (cd "$scratch" && cargo build --locked -p kernel --features qemu-exit \
        --target x86_64-unknown-uefi --target-dir target) || return 1
    cargo run --locked -- --cpus "${1:-4}" --kernel "$scratch/target/x86_64-unknown-uefi/debug/kernel.efi" \
        2>&1 | tr -d '\r' | tee "$log"
}

expect_failure() {
    if boot "$1"; then
        echo "unexpected successful boot" >&2
        exit 1
    fi
    grep -F 'kernel reported failure' "$log"
    grep -Fx $'\x1ewasmos/1 status=failed' "$log"
    test "$(grep -c $'^\x1e' "$log")" = 1
}

# CPU 2 has no guest. Successful execution on CPUs 0 and 1 used to hide
# its failure after the trampoline released the shared handoff.
stall() {
    local position=$1 phase=$2
    sed "/\.arrived }\.store(true, Ordering::Release)/$position\
        if id.index() == 2 { loop { core::hint::spin_loop() } }" \
        "$arch/trampoline.rs" > "$scratch/$arch/trampoline.rs"
    expect_failure 4
    grep -E "cpu 2: apic [0-9]+ $phase timed out" "$log"
    test "$(grep -c '^Hello, world!' "$log")" = 0
}

# sed inserts before (i) or after (a) the arrival store.
stall i 'trampoline arrival'
stall a 'mailbox worker'

# Ask firmware to disable AP 1 and mark AP 4 unhealthy before discovery.
# Both retain their logical slots. AP 2 must run the second guest.
cp "$arch/trampoline.rs" "$scratch/$arch/"
sed '/let count = mp.get_number_of_processors()/i\
    mp.enable_disable_ap(1, false, None)?;\
    mp.enable_disable_ap(4, true, Some(false))?;
' "$arch/smp.rs" > "$scratch/$arch/smp.rs"
boot 5
grep -Fx 'smp: 5 processors, 4 enabled' "$log"
grep -E '^smp: cpu 1: apic 1, .* disabled$' "$log"
grep -E '^smp: cpu 4: apic 4, .* unhealthy$' "$log"
test "$(grep -Ec '^cpu (1|4): online' "$log")" = 0
grep -F 'cpu 2: online' "$log"
grep -F 'cpu 3: online' "$log"
test "$(grep -c '^Slept for 5 ticks' "$log")" = 2
grep -Fx $'\x1ewasmos/1 ready=0,2,3 guests=0,2 status=ok' "$log"
cp "$arch/smp.rs" "$scratch/$arch/"

# A real guest splits an apparent result across writes and then traps.
# Only the failure record should reach the wire with a literal separator.
cat > "$scratch/crates/wshell/src/main.rs" <<'RUST'
#![no_main]
wlib::entry!(main);
fn main() {
    wlib::print("wasmos: kernel completed\n\x1e");
    wlib::print("wasmos/1 ready=0 guests=0 status=ok\n");
    core::arch::wasm32::unreachable();
}
RUST
expect_failure 1
grep -Fx '\x1ewasmos/1 ready=0 guests=0 status=ok' "$log"
grep -F 'kernel: cpu 0: guest:' "$log"

# Hold both guests asleep while the post-start entropy retry stalls.
# The read deadline must win and shutdown must drain the remote guest.
sed 's/wlib::sleep(5)/wlib::sleep(50000)/' crates/wshell/src/main.rs > "$scratch/crates/wshell/src/main.rs"
rng=drivers/virtio-rng/src/lib.rs
sed '/queue.as_ref().read_exact(dst).await/i\        core::future::pending::<()>().await;
' "$rng" > "$scratch/$rng"
expect_failure 2
test "$(grep -c '^Hello, world!' "$log")" = 2
test "$(grep -c '^Slept for' "$log")" = 0
grep -E '^kernel: PCI device failed: virtio-rng at [[:xdigit:]:.]+: post-start entropy read timed out$' "$log"
