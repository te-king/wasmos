#!/usr/bin/env bash
# Inject exceptions, startup and workload faults in scratch kernels only.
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

# Console availability is independent of the workload verdict. Without
# a route, or with the first IRQ acknowledged but never delivered to the
# writer, normal output must stop. Emergency framing still has to work.
expect_console_loss() {
    boot 2
    test "$(grep -c $'\x1e' "$log")" = 1
    grep -Fx $'\x1ewasmos/1 ready=0,1 guests=0,1 status=ok' "$log"
    test "$(grep -Ec 'platform: UEFI|uart: TX|Hello, world!' "$log")" = 0
}

sed 's/reserve(port, board.uart_irq)/reserve(port, None)/' "$arch/boot.rs" > "$scratch/$arch/boot.rs"
expect_console_loss
cp "$arch/boot.rs" "$scratch/$arch/"

console=crates/kernel/src/console.rs
sed 's/TX.raise()/core::hint::spin_loop()/' "$console" > "$scratch/$console"
expect_console_loss
cp "$console" "$scratch/$console"

# Overwrite the oldest boot records before a console subscribes. The
# reader must report the gap, deliver the tail, then follow live records.
main=crates/kernel/src/main.rs
sed '/console::run(timer/i\    for n in 0..80 { crate::logln!("backlog {n}"); }' "$main" > "$scratch/$main"
boot 2
grep -E '^log: lost [1-9][0-9]* records$' "$log"
grep -Fx 'backlog 79' "$log"
test "$(grep -cFx 'Slept for 5 ticks' "$log")" = 2
test "$(grep -c $'\x1e' "$log")" = 1
cp "$main" "$scratch/$main"

# Exercise the installed IDT before enabling interrupts. Inject only in
# scratch images, leaving the regular boot path and stack untouched.
probe() {
    sed "/int::INTERRUPT_TABLE.load();/a\\        $1" \
        "$arch/boot.rs" > "$scratch/$arch/boot.rs"
}

probe 'interrupts::int3();'
boot 4
test "$(grep -cFx 'EXCEPTION: BREAKPOINT' "$log")" = 4
grep -Fx $'\x1ewasmos/1 ready=0,1,2,3 guests=0,1 status=ok' "$log"

probe 'unsafe { core::arch::asm!("ud2") };'
expect_failure 1
grep -E 'cpu 0: invalid opcode at 0x[[:xdigit:]]+' "$log"

# A selector beyond the GDT limit supplies a nonzero error code.
probe 'unsafe { core::arch::asm!("mov ds, ax", in("ax") 0xfff8u16) };'
expect_failure 1
grep -E 'cpu 0: general protection fault at 0x[[:xdigit:]]+, error code 0xfff8' "$log"

# A canonical address outside OVMF's identity map. First fault on a read,
# then fault during exception delivery to exercise the double-fault IST.
probe 'unsafe { core::arch::asm!("mov rax, [rax]", inout("rax") 0x600000000000u64 => _) };'
expect_failure 1
grep -E 'cpu 0: page fault at 0x[[:xdigit:]]+, accessing 0x600000000000 \(PageFaultErrorCode' "$log"

probe 'if id == CpuId::BSP { unsafe { core::arch::asm!("mov rsp, {0}", "ud2", in(reg) 0x600000000000u64, options(noreturn)) } }'
expect_failure 1
grep -E 'cpu 0: double fault at 0x[[:xdigit:]]+, last page fault at 0x5fffffff[[:xdigit:]]{4}' "$log"
cp "$arch/boot.rs" "$scratch/$arch/"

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

# Negotiate a single descriptor. Both boot reads and the cancelled
# post-start read's retry must make progress through the same queue.
rng=drivers/virtio-rng/src/lib.rs
sed 's/^const QUEUE_SIZE: u16 = .*;/const QUEUE_SIZE: u16 = 1;/' "$rng" > "$scratch/$rng"
grep -Fx 'const QUEUE_SIZE: u16 = 1;' "$scratch/$rng"
boot 2
grep -E '^entropy: .* two 16-byte reads passed$' "$log"
grep -E '^rng: .* post-start read passed$' "$log"
cp "$rng" "$scratch/$rng"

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
sed '/queue.as_ref().read_exact(dst).await/i\        core::future::pending::<()>().await;
' "$rng" > "$scratch/$rng"
expect_failure 2
test "$(grep -c '^Hello, world!' "$log")" = 2
test "$(grep -c '^Slept for' "$log")" = 0
grep -E '^kernel: PCI device failed: virtio-rng at [[:xdigit:]:.]+: post-start entropy read timed out$' "$log"
