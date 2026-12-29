#!/usr/bin/env bash
# Inject exceptions, startup and workload faults in scratch kernels only.
set -euo pipefail
cd "$(dirname "$0")/.."
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
cp -R .cargo Cargo.toml Cargo.lock rust-toolchain.toml build.rs src crates drivers "$scratch/"
arch=crates/kernel/src/arch/x86_64
log="$scratch/boot.log"

# Match literal Rust source, including punctuation. An ambiguous or stale
# anchor must stop the test before it can boot the wrong image.
edit_once() {
    local text=$1 action=$2 anchor=$3 code=$4
    # Strip through the first (#) and last (##) match. Different suffixes
    # mean multiple matches, even when they share characters.
    local suffix=${text#*"$anchor"}
    if [[ -z $anchor || $text == "$suffix" || ${text##*"$anchor"} != "$suffix" ]]; then
        echo "expected exactly one occurrence of '$anchor'" >&2
        return 1
    fi
    case "$action" in
        before) code="$code"$'\n'"$anchor" ;;
        after)  code="$anchor"$'\n'"$code" ;;
        replace) ;;
        *) echo "unknown edit '$action'" >&2; return 1 ;;
    esac
    printf '%s%s%s\n' "${text%%"$anchor"*}" "$code" "$suffix"
}

inject() {
    local file=$1
    # Each probe starts from the original, even when several target one file.
    edit_once "$(<"$file")" "$2" "$3" "$4" > "$scratch/$file" || {
        echo "could not inject fault in $file" >&2
        return 1
    }
}

# Include overlapping occurrences and a near match with different punctuation.
test "$(edit_once 'aXa.a' replace 'a.a' 'ok')" = 'aXok'
for input in 'aXa' 'a.a a.a' $'a.a\na.a' 'a.a.a'; do
    if edit_once "$input" replace 'a.a' 'change' >/dev/null 2>&1; then
        echo "accepted missing or ambiguous fault anchor in '$input'" >&2
        exit 1
    fi
done

target=x86_64
boot() {
    local cpus=$1
    shift
    local features=()
    if [[ $target == x86_64 ]]; then features=(--features qemu-exit); fi
    : > "$log"
    (cd "$scratch" && cargo build --locked -p kernel "${features[@]}" \
        --target "$target-unknown-uefi" --target-dir target) || return 1
    cargo run --locked -- --arch "$target" --cpus "$cpus" "$@" \
        --wasmos-kernel "$scratch/target/$target-unknown-uefi/debug/kernel.efi" \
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
# a route, or with the IOAPIC pin left masked so the first TX interrupt
# never reaches the writer, normal output must stop. Emergency framing
# still has to work.
expect_console_loss() {
    boot 2
    test "$(grep -Ec 'platform: UEFI|uart: TX|Hello, world!' "$log")" = 0
}

inject "$arch/boot.rs" replace 'reserve(port, board.uart_irq)' 'reserve(port, None)'
expect_console_loss

# With normal log replay offline, the emergency line must retain the first
# failed driver's name, PCI address and original cause.
rng=drivers/virtio-rng/src/lib.rs
inject "$rng" replace 'if !Self::supports(function.id()) {' 'if Self::supports(function.id()) {'
expect_failure 2
grep -E '^kernel: PCI driver startup failed: virtio-rng at [[:xdigit:]:.]+: not a modern virtio entropy device$' "$log"
test "$(grep -Ec '^pci: |^uart: TX|^Hello, world!' "$log")" = 0
cp "$rng" "$scratch/$rng"
cp "$arch/boot.rs" "$scratch/$arch/"

inject "$arch/int.rs" replace 'apic.enable_irq(irq);' ''
expect_console_loss
cp "$arch/int.rs" "$scratch/$arch/"

# Overwrite the oldest boot records before a console subscribes. The
# reader must report the gap, deliver the tail, then follow live records.
main=$arch/mod.rs
inject "$main" before 'startup.processors.report' 'for n in 0..80 { log::info!("backlog {n}"); }'
boot 2
grep -E '^log: lost [1-9][0-9]* records$' "$log"
grep -Fx 'backlog 79' "$log"
test "$(grep -cFx 'Slept for 5 ticks' "$log")" = 2
cp "$main" "$scratch/$main"

# Exercise the installed IDT before enabling interrupts. Inject only in
# scratch images, leaving the regular boot path and stack untouched.
probe() {
    inject "$arch/boot.rs" after 'int::INTERRUPT_TABLE.load();' "$1"
}

probe 'interrupts::int3();'
boot 4
test "$(grep -cFx 'EXCEPTION: BREAKPOINT' "$log")" = 4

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
    inject "$arch/trampoline.rs" "$position" \
        'unsafe { &(*handoff).next.arrived }.store(true, Ordering::Release);' \
        'if id.index() == 2 { loop { core::hint::spin_loop() } }'
    expect_failure 4
    grep -E "cpu 2: apic [0-9]+ $phase timed out" "$log"
    test "$(grep -c '^Hello, world!' "$log")" = 0
}

stall before 'trampoline arrival'
stall after 'mailbox worker'

# Ask firmware to disable AP 1 and mark AP 4 unhealthy before discovery.
# Both retain their logical slots. AP 2 must run the second guest.
cp "$arch/trampoline.rs" "$scratch/$arch/"
inject "$arch/smp.rs" before 'let count = mp.get_number_of_processors()' \
    'mp.enable_disable_ap(1, false, None)?;
    mp.enable_disable_ap(4, true, Some(false))?;'
boot 5 --expect-ready 0,2,3
grep -Fx 'smp: 5 processors, 4 enabled' "$log"
grep -E '^smp: cpu 1: apic 1, .* disabled$' "$log"
grep -E '^smp: cpu 4: apic 4, .* unhealthy$' "$log"
test "$(grep -Ec '^cpu (1|4): online' "$log")" = 0
grep -F 'cpu 2: online' "$log"
grep -F 'cpu 3: online' "$log"
test "$(grep -c '^Slept for 5 ticks' "$log")" = 2
cp "$arch/smp.rs" "$scratch/$arch/"

# Negotiate a single descriptor. Both boot reads and the cancelled
# post-start read's retry must make progress through the same queue.
inject "$rng" replace 'const QUEUE_SIZE: u16 = 8;' 'const QUEUE_SIZE: u16 = 1;'
boot 2
grep -E '^entropy: .* two 16-byte reads passed$' "$log"
grep -E '^rng: .* post-start read passed$' "$log"
cp "$rng" "$scratch/$rng"

# Stall on either side of Arm worker admission. Each failed launch must
# shut down before guest work, even when the debug job is already running.
arm_smp=crates/kernel/src/arch/aarch64/smp.rs
arm_failure() (
    target=aarch64
    expect_failure 2
    grep -E "^kernel: cpu 1: $1" "$log"
    test "$(grep -Ec 'Kernel panic|Hello, world!' "$log")" = 0
)
inject "$arm_smp" replace 'psci::cpu_on::<Hvc>(target,' 'psci::cpu_on::<Hvc>(0xff,'
arm_failure 'PSCI CPU_ON\(0x1\):'
inject "$arm_smp" before 'work::serve(cpu).await' 'core::future::pending::<()>().await;'
arm_failure 'mailbox worker timed out \(MPIDR 0x1\)'
inject "$arm_smp" after 'tick.await;' 'core::future::pending::<()>().await;'
arm_failure 'mailbox and timer check timed out \(MPIDR 0x1\)'
cp "$arm_smp" "$scratch/$arm_smp"

# A guest splits an apparent result across writes and traps mid-line.
# The kernel diagnostic must start on its own line.
# Only the failure record should reach the wire with a literal separator.
cp scripts/fixtures/trap.rs "$scratch/crates/wshell/src/main.rs"
expect_guest_trap() (
    target=$1
    expect_failure 1
    grep -Fx '\x1ewasmos/1 ready=0 guests=0 status=ok' "$log"
    grep -E '^kernel: cpu 0: guest:' "$log"
    test "$(grep -c 'Kernel panic' "$log")" = 0
)
expect_guest_trap x86_64
expect_guest_trap aarch64

# Hold both guests asleep while the post-start entropy retry stalls.
# The read deadline must win and shutdown must drain the remote guest.
cp scripts/fixtures/sleep.rs "$scratch/crates/wshell/src/main.rs"
inject "$rng" before 'queue.as_ref().read_exact(dst).await' 'core::future::pending::<()>().await;'
expect_failure 2
test "$(grep -c '^Hello, world!' "$log")" = 2
test "$(grep -c '^Slept for' "$log")" = 0
grep -E '^kernel: PCI device failed: virtio-rng at [[:xdigit:]:.]+: post-start entropy read timed out$' "$log"
