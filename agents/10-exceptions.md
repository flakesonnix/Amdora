# 10 — Exceptions and Faults

Normative specification for undefined instructions, unmapped memory,
unaligned access, divide-by-zero, host-fault handling while stepping,
`tl-run` error/exit codes, and register core dumps in TranslationLayer
(TL).

The key words **MUST**, **MUST NOT**, **SHOULD**, and **MAY** are to be
interpreted as in RFC 2119.

---

## 1. Scope, personalities, and vocabulary

### 1.1 Guest/host personalities

TL runs a *guest* binary by translating guest instructions into *host*
instructions. This document is written direction-agnostically and defines
two personality profiles. Both share one fault dispatcher; only the
guest-visible rows of the tables differ.

| Profile | Guest | Host | Hardest direction |
|---|---|---|---|
| `aarch64-on-x86_64` | AArch64 | x86-64 | suppressing/no-synthesising host `#DE` (see §6) |
| `x86_64-on-aarch64` | x86-64 | AArch64 | synthesising the guest `#DE` trap the host will not raise (see §6) |

If only one profile ships, the other profile's tables are still normative:
the unsupported direction **MUST NOT** be silently approximated by the
shipped direction's semantics.

### 1.2 Terms

| Term | Meaning |
|---|---|
| Guest PC / Host PC | Program counter in guest ISA / in translated host code. |
| Translation block (block) | Translated sequence for a contiguous guest range, with metadata (§7.2). |
| Faulting guest instruction | The single guest instruction that caused a fault. All fault state is reported at this boundary. |
| Deliverable fault | A fault the guest ISA/OS personality would report to the guest (usually as a signal). TL synthesises it; it is not an error in TL. |
| Fatal fault | A fault for which no guest handler exists, or TL-internal failure. TL stops and writes a core dump (§10). |
| Host fault | A signal raised by the host kernel in translated/helper code: `SIGSEGV`, `SIGBUS`, `SIGILL`, `SIGFPE`, `SIGTRAP`, `SIGABRT`. |
| Rewind point | The last fully-committed guest instruction boundary before the faulting instruction (§7). |

### 1.3 Principles

1. **Guest semantics win.** Where guest and host disagree (trap vs.
   no-trap, alignment fault vs. silent success, flags on trap), TL must
   make the guest-visible result identical to running on real guest
   hardware under the guest OS personality chosen by `tl-run`.
2. **Host faults never leak raw.** A host signal is translated through
   the block map before the guest sees anything. The guest signal's
   `si_addr` is a *guest* virtual address, never a host address.
3. **No silent repair.** TL must not zero-fill a missing page, skip a
   faulting load, substitute a result for a div-by-zero, or execute a
   "close enough" host instruction in place of an undefined guest
   instruction — except where §6 explicitly requires synthesis of the
   guest-defined result (AArch64 division by zero *is* defined).
4. **Fail-stop on TL bugs.** A fault that cannot be mapped to a guest
   instruction is a TL internal error, not a guest signal. Fabricating a
   guest `SIGSEGV` to hide a mistranslation is forbidden.
5. **Faults are per-thread.** Guest threads fault independently;
   register state is synchronised only for the faulting thread unless a
   core dump stops all threads (§10).
6. **A faulting instruction has no partial guest-visible effect**,
   unless the guest ISA itself defines one (e.g. x86 flags are undefined
   after `#DE`; a multi-page store that faults is handled per §4.5).
   TL must order spill/writeback so this holds, or record an undo (§7.3).

---

## 2. Fault taxonomy

| Class | TL code | Guest-visible result (default personality) | Fatal by default? |
|---|---|---|---|
| Undefined instruction | `TL_FAULT_UNDEFINED_INSTRUCTION` | `SIGILL` (`ILL_ILLOPC`) | Only if no guest `SIGILL` handler |
| Unmapped/unpermitted fetch | `TL_FAULT_FETCH` | `SIGSEGV` `SEGV_ACCERR` (or `SEGV_MAPERR` if unmapped) | Only if unhandled |
| Unmapped/unpermitted data | `TL_FAULT_DATA` | `SIGSEGV` (`SEGV_MAPERR`/`SEGV_ACCERR`), `SIGBUS` for file-backed beyond-EOF | Only if unhandled |
| Unaligned access where guest traps | `TL_FAULT_UNALIGNED` | Personality-dependent: `SIGSEGV`/`SIGBUS` `BUS_ADRALN` (§5.3) | Only if unhandled |
| Guest divide-by-zero / divide overflow | `TL_FAULT_DIVIDE_BY_ZERO` | `SIGFPE` `FPE_INTDIV` (x86 guest) or no trap (AArch64 guest, §6) | Only if unhandled and guest traps |
| FP divide-by-zero with trap unmasked | `TL_FAULT_FP_DIVIDE_BY_ZERO` | `SIGFPE` `FPE_FLTDIV` | Only if unhandled |
| Guest single-step complete | — (not a fault) | `SIGTRAP` `TRAP_TRACE` | No |
| Host fault, mappable to guest instruction | `TL_HOST_FAULT_MAPPED` | Translated per above rows | Per guest handling |
| Host fault, unmappable | `TL_ERR_HOST_FAULT_UNMAPPED` | none — TL aborts | **Yes** |
| Nested/double fault in fault path | `TL_ERR_DOUBLE_FAULT` | none — TL aborts | **Yes** |
| Unsupported ISA extension (feature-gated off) | `TL_FAULT_UNSUPPORTED_ISA` | `SIGILL` (same as undefined to guest) | Only if unhandled; dump records the distinction |

Internal errors (`TL_ERR_*`, §9.2) are distinct from guest faults: they
mean TL itself failed and the guest must not be told a story that
implies guest code was at fault.

---

## 3. Undefined instruction

### 3.1 Detection points

An encoding is *undefined for this personality* if any of the following
holds:

- the decoder rejects it (unallocated/reserved encoding, reserved bits
  set, permanently undefined);
- it is allocated but requires an ISA extension the personality does not
  expose (e.g. SVE/SME on an AArch64 guest profile without them; AVX-512
  `EVEX` on an x86 guest profile without it) → `TL_FAULT_UNSUPPORTED_ISA`;
- it is a guest system/exception instruction the personality does not
  implement for user mode (§3.3);
- execution *reaches* it dynamically, e.g. a branch into data, a
  mis-computed jump target, fall-through into a literal pool, or
  self-modifying code that produced new bytes.

Hard-decode failure at translation time and host `SIGILL` at run time
are the same guest fault reached by two paths (§3.4).

### 3.2 AArch64 guest

- `UDF` (`0x0000xxxx`, permanently undefined) → undefined-instruction
  exception.
- Unallocated encodings (including unallocated `Load/Store` classes and
  reserved `SVE`/`SME` encodings when unsupported) → undefined.
- `HLT`, `BRK`, `SVC`, `HVC`, `SMC`, `DCPS1/2/3`, `WFI`/`WFE` are **not**
  generically "undefined": they are guest exception-instruction
  semantics. In a user-mode personality, `SVC` is the syscall mechanism
  (handled by TL's syscall layer, not this section); `HVC`/`SMC`/`DCPS*`
  are undefined *for user mode* and must fault as undefined instruction
  rather than being passed to the host.
- `BRK` with an immediate the personality reserves for debuggers must
  follow the personality's breakpoint rule, not the undefined rule.
- An encoding that is *unpredictable* on real hardware is treated as
  undefined by TL: TL defines a deterministic fault where hardware
  defines nothing.

### 3.3 x86-64 guest

- `UD2` (`0F 0B`), `UD1` (`0F B9`), `UD0` (`0F FF`) → `#UD` →
  undefined instruction. (`UD1`'s ModRM is part of the faulting
  instruction length; the reported guest PC is the first byte.)
- Invalid opcodes, invalid ModRM/SIB forms, reserved `VEX`/`EVEX` bits,
  `LOCK`-prefixed instructions that forbid `LOCK`, operand forms that
  are `#UD` rather than `#GP` on the guest manual → undefined.
- Forms that raise `#GP` on real hardware (e.g. some privileged or
  segment-loading instructions in user mode) are **not** undefined
  instructions; they follow the personality's `#GP` mapping
  (conventionally `SIGSEGV` `SEGV_ACCERR` on Linux personalities). The
  decoder table must record the distinction per encoding — guessing
  "invalid ⇒ `SIGILL`" is wrong for `#GP` forms.

### 3.4 Translation-time vs. run-time, and lazy faults

1. The translator classifies every block `OK`, `UNDEFINED`, or
   `UNSUPPORTED_ISA`.
2. A block containing an undefined guest instruction is **not** rejected
   at load/translation time if it is merely *reachable in the static
   graph*: guest code may patch it, jump over it, or never execute it.
   TL emits a stub block (`block_kind = UNDEFINED`) that, **only when
   entered**, raises `TL_FAULT_UNDEFINED_INSTRUCTION` with guest PC =
   the undefined instruction's address.
3. Instructions before the undefined one in the same nominal block must
   execute normally (straight-line fall-through). Therefore block
   boundaries must be placed so that the undefined instruction is the
   first instruction of its stub, or the stub is entered via an explicit
   check at that PC. A block must never be wholly poisoned by an
   undefined instruction halfway through it.
4. Speculative/lookahead decode past a conditional branch into bytes
   that are never executed must not fault.
5. Host `SIGILL` whose host PC falls inside a translated block (e.g. a
   host encoding the host CPU rejects, or a corrupted block) is mapped
   back to the containing guest instruction and treated as undefined
   *only if* that guest instruction is itself undefined/unsupported;
   otherwise it is `TL_ERR_HOST_FAULT_UNMAPPED` (§7), because valid guest
   code must never produce host `SIGILL`.

### 3.5 Guest delivery

- Signal: `SIGILL`; `si_code` = `ILL_ILLOPC` (illegal opcode) or
  `ILL_ILFPUSPEC`/`ILL_ILFPINT` only where the personality defines them.
- `si_addr` = guest PC of the first byte of the faulting instruction.
- If the guest handles `SIGILL` and returns, execution resumes at that
  same guest PC (x86 `#UD` and AArch64 undefined are faults with a
  restartable PC) — TL must not advance past the instruction.
- The core dump (§10), when taken, records the raw guest bytes
  (4 bytes AArch64; up to 15 bytes x86-64) and `fault_class` plus
  `unsupported_isa` flag so a human can distinguish "bad bytes" from
  "extension not exposed".

---

## 4. Unmapped memory

### 4.1 What counts

A guest load, store, atomic, or instruction fetch whose effective
address range is not backed by a guest mapping with the required
permission at the instant of access:

- address in no VMA (never mapped, `munmap`ed, beyond stack growth);
- address in a VMA lacking the permission (read of a write-only page,
  write of a read-only page, execute of a non-executable page);
- address partially in a valid VMA and partially outside (the faulting
  address reported is the first inaccessible byte's guest address);
- file-backed range beyond EOF → `SIGBUS`/`BUS_ADRERR`, not `SIGSEGV`
  (personality-dependent, §4.4);
- guest stack overflow past the guard page → fetch/data fault on the
  guard, not silent TL stack growth.

### 4.2 Detection and mapping

1. **Host-arena fast path.** Guest memory is mirrored into a host
   reservation with guard pages. Most guest faults arrive as host
   `SIGSEGV`/`SIGBUS` with a host fault address. TL converts
   host→guest address through the arena offset and re-checks the guest
   VMA table: the host fault is a *guest* fault only if the converted
   address is in fact unmapped or unpermitted in the guest table.
2. **Helper path.** Memory helpers that walk guest tables (emulated
   atomics, string ops, unaligned emulation, syscall copies) check the
   guest VMA table *before* touching memory and raise the guest fault
   directly with the exact guest address and access type (§4.5).
3. **Fetch faults.** Instruction fetch from data or from a
   non-executable page: host instruction-cache/`NX` violation arrives as
   host `SIGSEGV` at a host PC inside the JIT region or at the arena.
   Classification requires the block/entry metadata (§7.2) plus the
   guest VMA check on the *target* guest PC. A jump to an unmapped guest
   address must fault as fetch, never jump into host space.
4. **Classification inputs** that must be recorded before delivery:
   guest PC, host PC, access type (`FETCH`/`READ`/`WRITE`/`ATOMIC`),
   access size, guest effective address (first faulting byte), host
   fault address, guest VMA result (`UNMAPPED`/`NO_PERM`/`BEYOND_EOF`).

A host fault whose converted address *is* mapped and permitted in the
guest is not a guest fault: it is a TL bug or an OS-level host problem
(§7.5) and must fail-stop.

### 4.3 Guest address reconstruction

The effective address **cannot** always be recomputed from registers at
the fault point (addressing may use a temporary, a post-increment, or a
vector gather element). The translator must therefore guarantee at
least one of:

- the effective guest address (or the register + offset needed to
  recompute it) is spilled to the thread's fault context immediately
  before each potentially-faulting access; or
- the faulting host instruction is a single memory op from a known
  register pair recorded in block metadata; or
- the access goes through a helper that receives the address explicitly.

"If the host faulted, recompute it later from the register file" is
only valid when block metadata proves recomputation is exact (§7.3).

### 4.4 Signal and `si_code` mapping (Linux-style personalities)

| Condition | Signal | `si_code` | `si_addr` |
|---|---|---|---|
| Fetch/data, no VMA | `SIGSEGV` | `SEGV_MAPERR` | guest VA of first bad byte |
| Fetch/data, VMA without permission | `SIGSEGV` | `SEGV_ACCERR` | guest VA of first bad byte |
| File-backed beyond EOF | `SIGBUS` | `BUS_ADRERR` | guest VA of first bad byte |
| Stack guard hit | `SIGSEGV` | `SEGV_MAPERR`/`SEGV_ACCERR` per VMA | guest VA |
| Unaligned where guest traps | §5.3 | `BUS_ADRALN` or `SEGV_ACCERR` per personality | guest VA |

Non-Linux personalities substitute their own table; the invariant
(`si_addr` is a guest VA; faulting guest PC is the instruction, not the
next one) does not change.

### 4.5 Multi-byte and partial accesses

- Before an emulated multi-byte access, TL checks the *entire* range.
  If any byte is inaccessible, the faulting instruction has performed
  **no** store bytes (pre-check), unless the guest ISA defines partial
  completion, in which case TL emulates byte-by-byte up to the faulting
  byte exactly as the ISA specifies.
- A single host memory op that crosses into a guard page may have
  written the accessible prefix before faulting on real hardware. For
  guest stores this is a correctness hazard: translators must either
  pre-check page-crossing stores, split them at page boundaries, or
  make them re-executable with an undo record (§7.3). "The host already
  wrote some bytes, close enough" is non-conforming.
- String/repeat instructions (x86 `REP MOVS` etc.) define partial
  completion through their count/index registers. TL's helper must
  update guest count/index registers to the point of failure, then
  deliver the fault with the *current* guest operand address — not
  restart the whole repeat from the original registers.
- Atomic operations are all-or-nothing: a faulting atomic writes
  nothing (§5.4 for misaligned atomics).

### 4.6 Protection changes and stale translations

`mprotect`/`munmap`/permission downgrade of a range containing
translated guest code invalidates affected blocks (or makes their entry
re-validate). A host fault caused by TL executing a stale block after a
downgrade is a TL bug (`TL_ERR_STALE_BLOCK`), not a guest fault, unless
the guest PC itself is now legitimately unmapped — in which case it is
a fetch fault at that guest PC (§4.2.3). Invalidation must be
thread-safe (epoch/generation counter per block, §7.2).

---

## 5. Unaligned access

### 5.1 Hardware asymmetry

| | AArch64 guest | x86-64 guest |
|---|---|---|
| Ordinary scalar load/store | Unaligned permitted for Normal memory when the alignment-fault enable (`SCTLR_EL1.A`) is clear — the default in typical OS personalities. Explicitly-aligned forms (`LDUR` is still unaligned-tolerant; `LDR` with alignment checking in some system settings…) — see §5.2. | Unaligned always permitted architecturally; may split cache lines/pages with performance cost. Alignment checking (`CR0.AM` + `EFLAGS.AC`) can raise `#AC`, rarely enabled. |
| Atomics, exclusives, `LDAR`/`STLR`, SIMD structure loads | Alignment is architecturally required; misaligned → alignment fault or unpredictable. | `LOCK`-prefixed ops must be naturally aligned (and within one cache line) or risk `#AC`/split-lock penalties; misaligned `LOCK` is not reliably atomic. |
| Device/guaranteed-alignment memory | Alignment fault. | n/a (x86 has no device-memory distinction for user accesses). |

The translator's job is to reproduce the **guest** row, not the host's.

### 5.2 AArch64 guest rules

1. Ordinary `LDR`/`STR`/`LDUR`/`STUR`, `LDP`/`STP` (paired forms have
   their own alignment rules per encoding), and SIMD `LDR`/`STR`
   single-structure accesses to Normal memory follow the personality's
   alignment setting. Default personality: **no fault**, data is
   transferred little-endian (guest endianness) even when misaligned.
2. The following fault on misalignment regardless of the ordinary
   setting: load/store exclusive (`LDXR`/`STXR` family and byte/half
   variants), `LDAR`/`STLR` and the `LDA*`/`STL*` family, atomic
   `LDADD`/`SWP`/`CAS` family, and SIMD load/store *multiple-structure*
   and *single-structure-to-one-lane* forms where the manual requires
   alignment. Misaligned instances → `TL_FAULT_UNALIGNED` before any
   byte is transferred or any reservation is taken.
3. If a personality enables alignment checking for ordinary accesses
   (non-default `SCTLR.A` equivalent), rule 2's fault applies to
   ordinary accesses too.
4. TL's *own* helpers (memcpy, syscall copies, signal-frame copies)
   may use arbitrarily unaligned host accesses; a helper's internal
   unaligned access is never a guest alignment fault. Alignment is
   judged at guest-instruction granularity only.

### 5.3 x86-64 guest rules

1. Ordinary unaligned accesses **never** fault for alignment alone.
   TL must not add alignment checks to ordinary x86 guest loads/stores
   merely because the AArch64 host prefers alignment (the host handles
   unaligned scalar SIMD/scalar accesses; only the atomic cases below
   need care).
2. `LOCK`-prefixed operations and x86 atomic RMWs: if the operand is
   misaligned, or crosses a cache-line/page boundary, the operation is
   not guaranteed atomic on the host and on some hosts traps or
   deadlocks. TL must either (a) emulate it under the TL atomics lock
   with a checked, whole-operand access, or (b) deliver the fault the
   guest personality defines for that case. It must never issue a host
   `LOCK` on a misaligned/crossing operand and claim atomicity.
3. If the personality enables alignment checking, misaligned accesses
   raise `#AC` → personality mapping (Linux: `SIGBUS`, `BUS_ADRALN`).
4. Vector `MOVUPS`/`MOVUPD` and string ops are unaligned by definition;
   checks apply only to their *aligned* counterparts' documented
   requirements, which x86 does not fault on in practice — TL follows
   the manual per encoding, recorded in the decoder table.

### 5.4 Delivering an alignment fault

- Check **before** the access, in the translator-inserted slow path or
  helper. Host alignmentfault signals are not used for guest alignment
  semantics (hosts on either side may simply perform the access).
- Signal/`si_code` per §4.4 personality row (AArch64-Linux personalities
  conventionally receive `SIGSEGV`; x86 `#AC` personalities `SIGBUS`
  `BUS_ADRALN`). `si_addr` = guest VA of the operand start (un-aligned
  address), `guest_pc` = faulting instruction.
- No bytes transferred, no exclusive reservation created/cleared as a
  side effect of the faulting atomic, flags/registers unchanged except
  personality-defined undefined-on-fault state.
- A **cross-page** unaligned access is judged on both alignment and
  mapping: if it is both misaligned-trapped and unmapped, the
  personality's priority applies (TL default: mapping fault wins for
  ordinary accesses; alignment wins for atomics that require alignment
  even to address). The chosen priority must be documented per
  personality and tested (§11).

---

## 6. Divide by zero and divide overflow: ARM64 vs. x86

This is the sharpest semantic mismatch between the ISAs. Getting it
wrong silently corrupts results in *both* directions.

### 6.1 Guest semantics (architectural)

#### 6.1.1 Integer division

| Case | AArch64 guest | x86-64 guest |
|---|---|---|
| Unsigned `/0` (`UDIV`, `DIV`) | Result **0**, no exception, no flags (AArch64 integer div sets no flags). | `#DE` fault → `SIGFPE` (`FPE_INTDIV`). Quotient/remainder registers **not** written; flags undefined. CS:IP/EIP points at the `DIV`. |
| Signed `/0` (`SDIV`, `IDIV`) | Result **0**, no exception. | `#DE` → `SIGFPE` (`FPE_INTDIV`). Dividend registers unchanged; flags undefined. |
| Signed overflow `INT_MIN / -1` | Result `INT_MIN` (wraps), no exception. Remainder semantics: `SDIV` result as above; `MSUB`-based remainder idioms in libraries follow from the operands, not from a trap. | `#DE` (quotient overflow) → `SIGFPE` (`FPE_INTDIV`), even though divisor ≠ 0. |
| Unsigned quotient overflow (sub-64-bit widths) | n/a (no sub-width result truncation trap; results are modulo 2^64/2^32 in the destination register). | `#DE` when the quotient does not fit the destination width (e.g. 8-bit `DIV r/m8`: quotient > 0xFF). |
| Remainder by zero | Compiler-idiom defined: AArch64 has no `REM` instruction; `a - (a/b)*b` with the `b=0` result 0 gives remainder `a`. TL must not invent a trap. | `IDIV`/`DIV` remainder is part of the same faulting instruction: on `#DE` neither quotient nor remainder is written. |

#### 6.1.2 Floating-point division

| Case | AArch64 guest | x86-64 guest |
|---|---|---|
| `x / 0`, `x≠0` | IEEE 754: `±Inf`, divide-by-zero flag in `FPSR` set. Traps **only** if `FPCR.DZE` (divide-by-zero exception trap enable) is set. | IEEE 754: `±Inf`, `MXCSR.DZ` flag set. Raises `#FE`→`SIGFPE` (`FPE_FLTDIV`) only if `MXCSR.DM` (mask) is clear. |
| `0/0`, `Inf/Inf` | `NaN`, invalid-operation flag; trap only if `FPCR.IOE`. | `NaN`, `MXCSR.IE`; trap only if `MXCSR.IM` clear. |
| Sign of zero/Inf, NaN payload propagation | Per IEEE/AArch64 manual. | Per IEEE/x86 manual. Payloads can differ in details; TL preserves guest payloads when emulating in helpers, maps flags (§6.4) rather than raw host status bits. |

### 6.2 Translating AArch64 guest → x86-64 host

Problem: the host `DIV`/`IDIV` *traps* where the guest must not.

1. For every guest `UDIV`/`SDIV`, the translator **MUST** emit a
   divisor test before any host divide:
   - divisor == 0 → result 0, skip host divide;
   - `SDIV` with dividend == `INT_MIN` and divisor == −1 (in the
     instruction's width) → result `INT_MIN`, skip host divide.
2. The test is a cold branch around the host divide; the common path
   (divisor ≠ 0, no overflow) incurs the compare but no call.
   Constant-folded cases (divisor is a known 0 at translation time) emit
   the constant result directly — at translation time, **not** as a
   translation-time fault, and the fold must only apply on the executed
   path (§3.4).
3. Catching host `#DE` (`SIGFPE`) and synthesising 0 is permitted only
   as a last-resort safety net (e.g. a divide inside a helper library):
   the handler must prove the host PC is that divide and that the
   guest-visible state is still at the rewind point (§7). It must not be
   the primary mechanism — a `#DE` mid-instruction leaves host register
   state where "result registers undefined" does not match AArch64's
   "result register = 0, others unchanged".
4. 128-bit and library divides (guest code calling compiler-rt/libgcc
   helpers, which themselves check for zero) run as ordinary guest code;
   TL adds no extra trap. Host library divides inside TL helpers follow
   the *helper's* contract, never the guest's §6.1.1 row.

### 6.3 Translating x86-64 guest → AArch64 host

Problem: the host `SDIV`/`UDIV` *does not trap* where the guest must.

1. For every guest `DIV`/`IDIV` (all widths), the translator **MUST**
   emit, before the host divide:
   - divisor == 0 test;
   - quotient-overflow test (signed `INT_MIN/-1` at the operand width;
     unsigned result-does-not-fit for sub-64-bit widths).
   On either condition: branch to the divide-fault helper **before**
   writing quotient, remainder, or dividend registers. The helper raises
   `TL_FAULT_DIVIDE_BY_ZERO` with `FPE_INTDIV` and the guest PC of the
   `DIV`/`IDIV`.
2. Host `SDIV` by zero returning 0 must never reach guest registers.
   "Let the host compute it and check afterwards" is wrong: by then the
   guest-visible writeback has happened with a wrong value.
3. Registers on delivery: dividend source registers (e.g. `DX:AX`,
   `EDX:EAX`) unchanged; flags left in the personality-defined state
   (x86 says undefined after `#DE`; TL must still deterministically
   preserve-or-clear them, and the core dump must say which — §10 —
   because guest handlers that inspect flags after `SIGFPE` exist).
4. If the guest `SIGFPE` handler fixes up registers and returns, the
   `DIV`/`IDIV` **re-executes** (it is a fault, restartable at the same
   guest PC). TL must not advance the PC past it or cache a "divisor was
   zero" verdict across the handler return.

### 6.4 Floating point

1. TL maintains a guest FP status mapping (`FPSR` ↔ `MXCSR`/x87 status)
   applied at block boundaries where the personality requires it;
   copying raw host status bits is forbidden (bit layouts and sticky-bit
   rules differ).
2. Trap enable translation: guest `FPCR.DZE`/`MXCSR.DM` style enables
   are honoured by an explicit check in the divide slow path (or
   FP-assist equivalent) producing `SIGFPE`/`FPE_FLTDIV` **after** the
   IEEE result/flags for the operation are formed, matching the guest
   manual's ordering. If the guest has traps masked (the overwhelmingly
   common case), no check beyond flag mapping occurs and no signal is
   raised for `x/0` on either ISA.
3. A host FP trap (`SIGFPE` from the host FPU) is classified by host PC
   mapping (§7) and re-delivered as the corresponding guest FP fault —
   never as an integer divide fault.

### 6.5 Worked examples (conformance targets)

| # | Guest | Instruction & operands | Required guest-visible outcome |
|---|---|---|---|
| D1 | AArch64 | `UDIV x0, x1, x2`, `x2=0` | `x0=0`, execution continues, no signal. |
| D2 | AArch64 | `SDIV w0, w1, w2`, `w1=0x80000000`, `w2=0xFFFFFFFF` | `w0=0x80000000`, continues. |
| D3 | x86-64 | `DIV r64`, divisor 0 | `SIGFPE`/`FPE_INTDIV` delivered at the `DIV`; `RAX`/`RDX` unchanged. Handler may fix divisor and resume → re-executes. |
| D4 | x86-64 | `IDIV r32`, `-2^31 / -1` | `SIGFPE`/`FPE_INTDIV`; no quotient written. |
| D5 | x86-64 | `DIV r/m8`, quotient would exceed 8 bits | `SIGFPE`/`FPE_INTDIV`. |
| D6 | either | `FDIV`/`FDIVS` `1.0/0.0`, traps masked | `+Inf`, DZ flag set in guest status, no signal. |
| D7 | either | `1.0/0.0`, divide-by-zero trap enabled | `SIGFPE`/`FPE_FLTDIV` after result+flag formed per manual. |
| D8 | either | divide-by-zero instruction in a never-executed speculative block | No signal; no state change. |

---

## 7. Stepping on a host fault

"Stepping" covers two overlapping duties: (a) single-stepping a guest
thread (debugger or guest `TF`/`SS` trap) through translated code, and
(b) recovering correctly when a *host* fault interrupts execution —
especially while stepping — so that the guest can be stopped, resumed,
or delivered a signal at an exact guest boundary.

### 7.1 Host fault entry contract

TL installs signal handlers (`SA_SIGINFO | SA_ONSTACK`) for `SIGSEGV`,
`SIGBUS`, `SIGILL`, `SIGFPE`, `SIGTRAP` on an alternate signal stack.
The handler's only jobs are:

1. capture `siginfo` + `ucontext` (host PC/SP, host general registers,
   host fault address where the OS provides it — Linux `siginfo.si_addr`
   / `uc_mcontext`; Darwin `__exception`/`__faultaddr` equivalents
   behind the host-abstraction layer);
2. find the faulting thread's TL state and the block containing the
   host PC;
3. classify (§7.4) and either handle inline or defer to the dispatcher
   with all other signals blocked appropriately.

The handler **MUST NOT** allocate, lock contended mutexes, format
strings, write core dumps, or call guest code. It runs on the faulting
thread's context; nested faults are guarded by a per-thread
`in_fault_handler` flag (§7.6).

### 7.2 Block metadata (prerequisite for stepping)

Every block records, in a generation-versioned, lock-free-read
structure:

```text
block {
  guest_start, guest_end          // guest PC range
  host_start, host_end            // host PC range (JIT arena offset)
  epoch                           // invalidation generation (§4.6)
  kind: OK | UNDEFINED | UNSUPPORTED | HELPER
  checkpoints[]                   // one per guest instruction that can fault:
                                  //   guest_pc, host_pc,
                                  //   fault_spill_slot / recompute recipe,
                                  //   writeback-order class (§7.3)
  host_bytes_hash                 // detects corrupted/reused JIT pages
}
```

Binary search by host PC over block intervals identifies the block;
search by guest PC (entry/lookup) identifies the block to execute.
A host PC in no block, in a freed epoch, or in the JIT arena but outside
`host_start..host_end` of its block is unmappable (§7.5).

### 7.3 Rewind points and partial effects

For each guest instruction, the translator emits it in one of three
classes:

| Class | Meaning | Examples |
|---|---|---|
| `RESTARTABLE` | No guest-visible effect occurs before the potentially-faulting host op; writeback happens after it. On fault: guest state = state before this instruction. | Ordinary load; checked div (§6); checked atomic. |
| `SPLITTABLE` | Committed prefix is well-defined: earlier guest instructions in the block stay committed; this instruction restarts. | Any instruction after a completed one in the same block. |
| `HELPER_COMMITTED` | Helper performs the access and updates guest state itself (including partial progress for repeat ops, §4.5); returns "fault at sub-address X with state Y". | Unaligned emulation, string ops, gathers, FP-assist. |

Rules:

- The **rewind point is the faulting guest instruction**, not the block
  entry, whenever earlier instructions completed. Guest PC in signals,
  dumps, and debugger stops is the faulting instruction's PC (faults) —
  x86 and AArch64 both report the faulting instruction for the faults
  in §§3–6, and TL follows that.
- Register/memory writeback for the faulting instruction must not have
  been committed before its faulting access (class `RESTARTABLE`), or
  must be exactly the ISA-defined partial state (class
  `HELPER_COMMITTED`). A host fault in the middle of a multi-op guest
  instruction translation with partial writeback and no undo record is a
  translator bug.
- On rewind, TL restores/synchronises the guest register file from the
  host register file *as of the checkpoint* (spilled slots), then
  resumes in the dispatcher (§7.4). Host-only scratch registers are
  never copied into guest registers.

### 7.4 Classification algorithm

```text
on_host_fault(thread, siginfo, ucontext):
    if thread.in_fault_handler:           -> DOUBLE_FAULT (fatal, §7.6)
    block = lookup_by_host_pc(ucontext.pc)
    if block == none or block.epoch stale:
        -> TL_ERR_HOST_FAULT_UNMAPPED (fatal, §7.5)   // NOT a guest signal
    if block.kind == HELPER and helper reports guest fault:
        -> deliver that guest fault at helper's recorded guest_pc
    checkpoint = block.checkpoint_for_host_pc(ucontext.pc)
    if checkpoint == none:
        -> TL_ERR_HOST_FAULT_UNMAPPED (fatal)         // fault in glue code
    sync_guest_state_to(checkpoint)                    // §7.3 rewind
    guest_pc  = checkpoint.guest_pc
    switch (classify(siginfo, guest_pc, fault context)):
        SIGILL in UNDEFINED/UNSUPPORTED block -> TL_FAULT_UNDEFINED_INSTRUCTION
        SIGSEGV/SIGBUS, guest VMA says unmapped/unpermitted
                                              -> TL_FAULT_FETCH / TL_FAULT_DATA (§4)
        SIGSEGV/SIGBUS, guest VMA says mapped+permitted
                                              -> TL_ERR_HOST_FAULT_UNMAPPED (fatal)
        SIGFPE, host PC is a synthesised-check divide (§6.2.3 safety net)
                                              -> apply §6 guest result, resume
        SIGFPE, guest FP trap               -> TL_FAULT_FP_DIVIDE_BY_ZERO (§6.4)
        SIGTRAP:
            if stepping && host_pc maps inside guest execution
                                              -> guest step trap (§7.5.1)
            else if software breakpoint     -> guest breakpoint trap
            else                            -> TL_ERR_HOST_FAULT_UNMAPPED unless
                                                  personality documents this TRAP source
    deliver guest fault (§8) or resume per §6 synthesis
```

### 7.5 Unmappable host faults

A host fault is **unmappable** if: host PC is in no live block/helper;
host PC is in a block but at no checkpoint; the converted fault address
is mapped+permitted for the guest; host `SIGILL` inside an `OK` block;
or host PC is in TL native code (dispatcher, helpers' own code, JIT
compiler) rather than translated guest code.

Consequences — all mandatory:

1. TL writes a core dump with `fault_class=TL_ERR_HOST_FAULT_UNMAPPED`
   (§10), including the host context verbatim in the host section.
2. TL terminates the process with the §9 exit code. It must not deliver
   a fabricated guest signal, must not retry the faulting host
   instruction, and must not resume the guest thread.
3. The faulting thread is stopped; other guest threads are stopped
   before the dump if the dump captures them (§10.4), otherwise the dump
   records `threads_captured=FAULTING_ONLY`.

#### 7.5.1 Stepping (`tf` / single-step) interaction

1. **Stepping mode** (guest `EFLAGS.TF`, guest `SS` bit, or `tl-run`
   debugger `--step`): blocks are executed with a boundary check at
   every guest instruction — either one-guest-instruction blocks or a
   step flag tested at each checkpoint. Block chaining is disabled for
   the stepped block so control cannot skip a boundary.
2. The host trap flag / host single-step mechanism is **translated**,
   never exposed: a host `SIGTRAP` is a guest step trap only if its host
   PC maps to a guest checkpoint boundary *and* all guest instructions
   up to that boundary have committed (§7.3). A host trap inside a
   helper, prologue, or dispatcher is TL-internal and is cleared and
   discarded (with the step re-armed), never reported to the guest.
3. **Priority when a step and a fault coincide.** If the stepped guest
   instruction faults (§§3–6) before completing, the fault wins: the
   guest receives the fault signal, not `SIGTRAP`/`TRAP_TRACE`. The
   pending step state is cleared, matching hardware practice where a
   faulting instruction does not also complete a trace step. If the
   instruction completes, the step trap is delivered at the *next*
   guest PC. Personality tables may refine this for breakpoint-type
   traps (`INT3`/`BRK` vs. trace), but fault > step-trap is the default.
4. **Stepping over a faulting instruction with a guest handler:**
   when the handler returns, the faulting instruction re-executes
   (§3.5, §6.3.4) and may fault again, step again, or complete. TL must
   preserve this loop faithfully; an anti-loop heuristic that kills the
   guest after N identical faults is forbidden in normal operation (a
   debugger `--max-same-faults` debugging aid may exist, default off,
   and must be visibly off in the dump header).
5. **Stepping into/out of helpers:** guest-visible stepping stops only
   at guest boundaries. Entering a TL helper for one guest instruction
   (unaligned atomic, string op) is one guest step, however many host
   instructions the helper runs.
6. **Watchpoints/breakpoints** are TL/debugger features layered on the
   same checkpoint machinery; a breakpoint hit is reported with the
   guest PC of the not-yet-executed instruction, and resuming re-arms
   stepping/breakpoint handling without executing the host breakpoint
   byte as guest code. Software breakpoint patching applies to *guest*
   bytes with block invalidation (§4.6), never by writing host bytes
   into a shared block in place.

### 7.6 Nested faults and signal-mask discipline

- While classifying/delivering a fault, the thread's fault-path signals
  are blocked; the guest signal being delivered follows the guest
  handler's mask semantics (§8).
- A second fault while `in_fault_handler` (including a fault in the
  guest signal-frame setup, stack push for delivery, or core-dump
  snapshot) is `TL_ERR_DOUBLE_FAULT`: TL stops trying to be clever,
  best-effort writes whatever dump state exists, and exits with the
  §9 code. It must not recurse into the guest handler.
- Host faults in TL's own signal stack / alt-stack overflow are
  unmappable by definition.

---

## 8. Delivering a guest fault

1. TL builds the guest signal frame exactly as the guest OS personality
   would (guest stack layout, guest `ucontext`/signal frame format,
   guest register snapshot at the rewind point). Host registers and host
   addresses appear nowhere in guest-visible memory.
2. `si_signo`, `si_code`, `si_addr` per §§4–6. The faulting thread's
   guest PC, as visible to the handler, is the faulting instruction.
3. If no guest handler is installed (default disposition): the guest
   terminates **by that signal**. TL first captures the §10 snapshot
   (`snapshot_point=PRE_DELIVERY`), writes the dump if configured
   (§10.5), then terminates per §9.3 (re-raise by default).
4. If a handler is installed: TL captures the snapshot, delivers, and
   marks the dump `delivered=SIGxxx handled=true`. A dump file is
   written only if `--dump-on-fault=all` or the guest later dies
   fatally; the in-memory snapshot is retained (bounded, per-thread)
   until the fault is resolved, so a later fatal dump can include
   `first_fault`.
5. Handler returns (`sigreturn` equivalent): TL restores guest state
   from the guest frame (handler may have edited registers/flags/context
   — that is legitimate guest behaviour TL must honour), clears
   `in_fault_handler`, and resumes at the guest PC *in the restored
   context*. TL must not cache its pre-delivery guest PC over a
   handler-modified one.
6. `SIGKILL`/`SIGSTOP` to the process/thread are host-level and are
   never translated through this path.

---

## 9. Error codes and `tl-run` exit codes

### 9.1 Two layers

- **Internal `tl_error`** (§9.2): what failed, used in logs, the
  machine-readable stderr line, and the core-dump header.
- **Process exit status** (§9.3): what the parent `waitpid` sees. This
  section is canonical for `tl-run`; other TL tools must not reuse these
  numbers with different meanings.

### 9.2 Internal error enum

```c
typedef enum tl_error {
    TL_OK = 0,
    // Guest faults (deliverable; not TL errors in themselves)
    TL_FAULT_UNDEFINED_INSTRUCTION = 1,  // §3, SIGILL
    TL_FAULT_UNSUPPORTED_ISA       = 2,  // §3.1, SIGILL (dump distinguishes)
    TL_FAULT_FETCH                 = 3,  // §4, SIGSEGV/SIGBUS
    TL_FAULT_DATA                  = 4,  // §4, SIGSEGV/SIGBUS
    TL_FAULT_UNALIGNED             = 5,  // §5, SIGSEGV/SIGBUS per personality
    TL_FAULT_DIVIDE_BY_ZERO        = 6,  // §6, SIGFPE FPE_INTDIV
    TL_FAULT_FP_DIVIDE_BY_ZERO     = 7,  // §6.4, SIGFPE FPE_FLTDIV
    // TL-internal fatals
    TL_ERR_HOST_FAULT_UNMAPPED     = 100, // §7.5
    TL_ERR_DOUBLE_FAULT            = 101, // §7.6
    TL_ERR_STALE_BLOCK             = 102, // §4.6
    TL_ERR_MISTRANSLATION          = 103, // invariant violated by translator
    TL_ERR_UNSUPPORTED_FORMAT      = 104, // loader: not a guest image
    TL_ERR_UNSUPPORTED_MACHINE     = 105, // loader: wrong guest ISA/OSABI
    TL_ERR_IO                      = 106, // host I/O reading guest image/backing
    TL_ERR_NOMEM                   = 107, // TL allocation / JIT arena exhausted
    TL_ERR_DEBUGGER                = 108, // debug/step session failure
    TL_ERR_USAGE                   = 109, // tl-run argument error
    TL_ERR_CORE_DUMP_FAILED        = 110, // §10.6 (secondary; never masks primary)
    TL_ERR_UNKNOWN                 = 111,
} tl_error_t;
```

Every fatal termination prints exactly one machine-readable line to
stderr (in addition to human text):

```text
tl-run: status-origin=tl error=TL_FAULT_DIVIDE_BY_ZERO code=6 guest-pc=0x... fault-addr=0x... exit=247
```

`status-origin=guest` is used when the exit status came from the guest
(§9.3), so scripts can disambiguate the reserved range.

### 9.3 Process exit status

| Status | Meaning |
|---|---|
| `0` | Guest exited with code 0. |
| `1`–`239` | Guest exit code, propagated verbatim (`status-origin=guest` in log). |
| `240` | `TL_ERR_USAGE` — bad `tl-run` arguments. |
| `241` | Guest image not found / cannot open (`TL_ERR_IO` at load). |
| `242` | `TL_ERR_UNSUPPORTED_FORMAT` / `TL_ERR_UNSUPPORTED_MACHINE` — cannot execute this image. |
| `243` | `TL_ERR_HOST_FAULT_UNMAPPED`, `TL_ERR_MISTRANSLATION`, or other TL invariant violation. |
| `244` | Fatal `TL_FAULT_UNDEFINED_INSTRUCTION` / `TL_FAULT_UNSUPPORTED_ISA` (unhandled guest `SIGILL`). |
| `245` | Fatal `TL_FAULT_FETCH` / `TL_FAULT_DATA` (unhandled guest memory fault). |
| `246` | Fatal `TL_FAULT_UNALIGNED` (unhandled). |
| `247` | Fatal `TL_FAULT_DIVIDE_BY_ZERO` / `TL_FAULT_FP_DIVIDE_BY_ZERO` (unhandled). |
| `248` | `TL_ERR_DOUBLE_FAULT`. |
| `249` | `TL_ERR_NOMEM` — TL resource exhaustion (not guest `ENOMEM`). |
| `250` | `TL_ERR_DEBUGGER` — debugger/step session ended abnormally. |
| `251` | `TL_ERR_IO` after load (backing-file/host I/O failure). |
| `252` | Terminated by a host signal to `tl-run` itself before guest status was known (not re-raised; see §9.4). |
| `253` | Reserved. |
| `254` | Reserved. |
| `255` | `TL_ERR_UNKNOWN`, or guest exit code ≥ 240 clamped (see below). Diagnostic line always carries the exact guest code. |

Rules and trade-offs — stated, not hidden:

1. **Guest exit codes 240–255 are reserved.** A guest calling
   `_exit(243)` is reported as status `255` with
   `status-origin=guest guest-exit=243 status-clamped` on stderr.
   `--guest-exit-passthrough` disables the reservation (TL fatals then
   also exit `255`... no: with passthrough on, TL fatals use `243`–`251`
   still and the ambiguity is the caller's explicit choice; the stderr
   `status-origin` line remains the disambiguator). Default is reserved.
2. Shell conventions `126`/`127` are **not** special-cased by `tl-run`;
   they are ordinary guest codes in `1..239`. Scripts must use
   `status-origin`, not folklore, to tell a TL failure from a guest one.
3. A **handled** guest fault (§8.4) never sets a `24x` exit status.
   `244`–`247` mean "fault occurred and the guest died of it".
4. Core-dump failure (§10.6) never replaces the primary code above; it
   is reported in the dump header of the *next* dump and on stderr as
   `secondary=TL_ERR_CORE_DUMP_FAILED`.

### 9.4 Guest killed by a signal

Default (`--reraise-guest-signal`, on): after any dump is written,
`tl-run` resets the disposition of the guest's terminating signal to
default and re-raises it on itself, so the parent observes
`WIFSIGNALED` with the guest's signal number (shell sees `128+sig`).
This is the only path that makes `waitpid` status truthful for signal
death.

With `--no-reraise`: `tl-run` exits with plain status `128 + signo`
(and `status-origin=guest-signal` on stderr). Do not combine this with
expectations of `WIFSIGNALED`.

A signal delivered to `tl-run` *itself* (e.g. user `Ctrl-C` → `SIGINT`)
with no guest status yet: `tl-run` forwards it to the guest thread(s)
if the personality defines forwarding, else terminates the guest and
exits `252` (or re-raises if `--reraise-host-signal` is set). It must
not exit `0`.

---

## 10. Core dump of registers

### 10.1 When

A dump is captured (in memory, then written per §10.5) when:

- a fatal fault (§2) kills the guest;
- an unmappable host fault / double fault occurs (§7.5–7.6);
- the guest is terminated by a signal for which a dump is requested
  (`--dump-on-signal`, default on for `SIGILL`/`SIGSEGV`/`SIGBUS`/
  `SIGFPE`, off for others);
- `--dump-on-fault=all` is set (every deliverable fault, §8.4).

Normal guest exit never dumps. A handled fault dumps only under
`--dump-on-fault=all`.

### 10.2 Format: `TLCORE` v1

Primary format is a self-describing binary file, written atomically
(tmpfile in the target directory + `rename`), mode `0600`. Layout:

| Section | Contents |
|---|---|
| Header (256 B, fixed) | `magic="TLCORE1\n"`, `format_version=1`, `header_len`, `personality` (`aarch64-on-x86_64`/`x86_64-on-aarch64`/…), `host_arch`, `endianness`, `build_id`, `tl_run_version`, `pid`, `faulting_tid`, `timestamp_unix_ns`, `section_table[]` (type, offset, length per section — unknown sections skipped by length), `primary_tl_error`, `exit_status`, `snapshot_point`, `--scrub-host-addresses` flag state, `--max-same-faults` state (§7.5.1.4). |
| Fault note | `fault_class` (`tl_error`), guest signal (`signo`, `si_code`), guest fault address, host fault address, host signal, access type/size, guest instruction bytes (4 B AArch64 / up to 15 B x86-64), decoded mnemonic if the decoder has one (`""` = unknown, allowed). |
| Guest registers (faulting thread) | §10.3 tables, exactly as synchronised at the rewind point. |
| Host registers (faulting thread) | Host `ucontext` general registers + host PC/SP at the fault, labelled host. Never merged with guest registers. |
| Translation metadata | Faulting block: guest range, host range (offset in JIT arena preferred; absolute host address only if scrubbing off), epoch, kind, checkpoint guest PC; first-fault record if the fault was delivered before (§8.4). |
| Guest mappings (relevant) | VMAs overlapping the fault address and the guest stack; `path` truncated to 240 B, `anon`/`file`/`stack` kind, perms, `guest_base`. |
| Threads | One register block per captured guest thread (§10.4); faulting thread marked. |
| Guest memory (opt-in) | §10.5. Default: none beyond §10.3 note. |
| JSON manifest | Human/script-readable summary (same fields, UTF-8). The binary sections are authoritative. |

Versioning: readers must reject `format_version > supported` with a
clear error, and must skip unknown sections within a known version.
Header fields are fixed-width little-endian integers; padding is zero
(deterministic dumps for identical inputs, modulo timestamp/PID/host
addresses).

### 10.3 Register sets

Captured **after rewind/sync** (§7.3) and **before** guest handler
delivery (`snapshot_point=PRE_DELIVERY`) for fatal dumps; for fatal
dumps after a handler ran and died later, `snapshot_point` records the
final fatal point and `first_fault` preserves the earlier snapshot's
identity (not its full registers, unless `--dump-on-fault=all`).

AArch64 guest:

```text
x0..x30, sp, pc
pstate (N,Z,C,V + DAIF-relevant bits as personality exposes)
nzcv (separate copy permitted; must agree with pstate)
tpidr_el0 (guest TLS shadow)
v0..v31 (128-bit each; 256/512-bit only if personality exposes SVE/SIMD-extended)
fpcr, fpsr
```

x86-64 guest:

```text
rax rbx rcx rdx rsi rdi rbp rsp r8..r15, rip
rflags (with TF/AC state as synthesised for the guest, §7.5.1)
fs_base, gs_base (guest shadow values)
xmm0..15 (16 B each; ymm/zmm upper halves only if personality exposes AVX/AVX-512,
          recorded widths in header)
mxcsr, x87 control word, x87 status word
```

In both cases: also record each register's *width actually exposed by
the personality*. Zero-extended upper bits are recorded as captured,
not normalised — a dump that hides a truncation bug is useless. On
trap-flags-undefined instructions (§6.1.1), the dump records the flags
value TL left (§6.3.3) plus `flags_undefined_on_fault=true`.

### 10.4 Multi-thread capture

On a fatal dump with `threads=all` (default when the guest has >1
thread): TL stops all guest threads at guest boundaries (or at their
current checkpoints if already inside a block), captures each thread's
guest registers with its own guest PC/block, then writes the dump.
Threads that cannot be stopped within a bounded wait are recorded as
`state=RUNNING_UNCAPTURED` — the dump must say so rather than invent
registers. `--threads=faulting-only` skips this.

### 10.5 Privacy and memory contents

Registers and stacks leak secrets (keys, tokens, paths). Therefore:

- Default `--core-memory=none`: **no guest memory bytes** beyond the
  faulting instruction bytes (§10.2) and VMA metadata. Registers are
  still captured (they are the point of the dump) — call this out in
  `--help`.
- `--core-memory=stack`: guest stack pages of the faulting thread.
- `--core-memory=fault-page`: the page(s) around the fault address, if
  readable.
- `--core-memory=all`: all guest VMAs (for offline repro; may be huge —
  TL must stream, not buffer whole guest memory).
- Environment *values* are never dumped (names+count only if at all).
- `--scrub-host-addresses` (default on for `--core` files sent anywhere
  but the user's disk; `tl-run` docs must say so): host addresses are
  replaced with arena-relative offsets, host PC/SP become offsets,
  paths in host VMAs truncated. ASLR bases are never sufficient
  "anonymisation" on their own — scrubbing is explicit.
- `0600`, atomic write, refusal to overwrite an existing non-regular
  file or a symlink target (use `O_NOFOLLOW`-equivalent open).

### 10.6 Dump failure handling

If writing the dump fails (disk full, permission, ENOSPC):

1. print `secondary=TL_ERR_CORE_DUMP_FAILED` + host `errno` to stderr;
2. keep the primary `tl_error` and exit status (§9) unchanged;
3. print the §10.3 register snapshot as text to stderr (bounded:
   faulting thread only) so the crash is still diagnosable;
4. never retry the faulting guest instruction to "make room".

Default dump path: `./tl-run.core` (or `--core=PATH`); `--core=none`
disables (still prints the text snapshot on fatal faults). SIGSEGV-class
capture uses only async-signal-safe operations until the dispatcher
re-enters normal context (§7.1).

### 10.7 Text snapshot (stderr)

Regardless of binary dump success, a fatal fault prints a bounded text
block: fault class, guest PC, guest fault address, host PC (scrubbed
per §10.5), guest registers of the faulting thread, block range,
`tl_error` name, exit status. This is the format support asks users to
paste — it must not include guest memory contents beyond instruction
bytes.

---

## 11. Conformance tests (minimum)

| ID | Scenario | Expected |
|---|---|---|
| T1 | AArch64 `UDF` reached by fall-through after valid insns | Prior insns committed; `SIGILL` at `UDF` PC; handler resume re-faults. |
| T2 | Jump into data bytes decoded as undefined | `SIGILL`/`TL_FAULT_UNDEFINED_INSTRUCTION`, exit `244` if unhandled. |
| T3 | Undefined encoding in skipped-over block | No fault until executed; patching bytes then executing works. |
| T4 | Load from unmapped VA, handler installed, handler returns after mapping page | Re-executed load succeeds. |
| T5 | Store crossing mapped→unmapped page boundary | No partial bytes stored (pre-check/split), fault at first bad byte. |
| T6 | Fetch from `PROT_READ` (non-exec) page | `TL_FAULT_FETCH`, `SEGV_ACCERR`. |
| T7 | Misaligned ordinary AArch64 load (default personality) | Wrong result must not occur: correct little-endian value, no fault. |
| T8 | Misaligned `LDXR`/`CAS` AArch64 | `TL_FAULT_UNALIGNED` before transfer; no reservation side-effect. |
| T9 | Misaligned x86 `LOCK XADD` crossing cache line | Emulated atomically or personality fault; never torn host `LOCK`. |
| T10 | §6.5 D1–D8 (all divide cases, both personalities) | Exact table outcomes, flags, handler-resume behaviour. |
| T11 | Single-step over faulting load, no handler | Fault signal, no `SIGTRAP`; step state cleared. |
| T12 | Single-step over completing instruction | `SIGTRAP` at next guest PC; host stepping artefacts not visible. |
| T13 | Step into helper-emulated unaligned atomic | Exactly one guest step trap. |
| T14 | Host `SIGSEGV` at host PC in no block | `TL_ERR_HOST_FAULT_UNMAPPED`, exit `243`, dump with host section; no guest signal fabricated. |
| T15 | Nested fault during signal-frame setup | `TL_ERR_DOUBLE_FAULT`, exit `248`, bounded dump attempt. |
| T16 | Guest `_exit(42)` / `_exit(243)` | Status `42` / clamped `255`+`status-origin=guest guest-exit=243`. |
| T17 | Guest dies by unhandled `SIGSEGV`, default flags | Parent sees `WIFSIGNALED/SIGSEGV`; dump written before re-raise. |
| T18 | Core dump parse: registers at rewind point, multi-thread capture, scrubbing on/off | Section validation, modes `0600`, no env values, unknown-section skip. |
| T19 | Permission downgrade then execute stale block | `TL_ERR_STALE_BLOCK` or fetch fault at guest PC — never silent execution of stale code. |
| T20 | `REP MOVS` faulting mid-repeat | Count/index registers reflect partial progress; resume completes remainder. |

Each test must run under both personality profiles the build ships,
and the test harness must assert the machine-readable stderr line
(`§9.2`) as well as exit status, so reserved-code clamping (T16) cannot
pass accidentally.

---

## 12. Invariants (summary)

1. Guest-visible results — value, flags side-effects where defined,
   signal, `si_code`, `si_addr`, guest PC — are identical to the guest
   architecture + personality, in both translation directions (§§3–6).
2. Integer divide-by-zero and overflow are *synthesised* per guest row
   (§6.2–6.3); FP divide-by-zero follows IEEE + trap-enable translation
   (§6.4).
3. Every host fault is classified through block metadata to a guest
   checkpoint, or the process fails stop with a dump (§7). Stepping
   never exposes host trap machinery, and fault-beats-step (§7.5.1).
4. A faulting guest instruction commits nothing guest-visible except
   ISA-defined partial state (§7.3, §4.5).
5. `tl-run` exit status distinguishes guest exit, guest signal death,
   handled faults (no `24x`), and TL fatals (`240`–`251`), with a
   machine-readable disambiguator on stderr (§9).
6. Fatal faults dump registers at the rewind point in a versioned,
   privacy-conscious `TLCORE` file, and dump failure never masks the
   primary error (§10).
