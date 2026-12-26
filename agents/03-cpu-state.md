# Agent 03 — ARM64 CPU State and AAPCS64 (macOS) Calling Convention

This document defines the architectural CPU state for the translation layer:
the register file, program counter, stack pointer, condition flags
(`NZCV`/`PSTATE`), the 128-bit FP/SIMD register file, W-register aliasing,
stack alignment, the macOS AAPCS64 calling convention at function boundaries,
and how guest calls are marshalled to host calls (and back).

The state struct is a **host in-memory representation**, owned by one guest
thread/vCPU. It is not a guest-memory serialization format: guest pointers in
it are guest virtual addresses, and the byte order of the vector registers is
little-endian (AArch64 on macOS is little-endian) regardless of host.

## 1. CPU state struct

```c
#pragma once
#include <stdint.h>
#include <stdbool.h>

typedef union {
    _Alignas(16) uint8_t  u8[16];
    uint16_t u16[8];
    uint32_t u32[4];
    uint64_t u64[2];
    float    f32[4];
    double   f64[2];
#if defined(__SIZEOF_INT128__)
    __uint128_t u128;          /* full Q register */
#endif
} aarch64_qreg_t;              /* one v0-v31 register; lane 0 is least
                                  significant / lowest address */

typedef struct _Alignas(16) aarch64_cpu_state {
    uint64_t x[31];            /* x0-x30. x29 = FP, x30 = LR (see §5) */
    uint64_t sp;               /* stack pointer, stored separately from x[] */
    uint64_t pc;               /* next guest instruction to execute */
    uint32_t nzcv;             /* PSTATE.NZCV, bits 31:28 only (see §3) */
    uint32_t fpsr;             /* companion FP status flags, see §4 */
    uint32_t fpcr;             /* companion FP control, see §4 */
    aarch64_qreg_t v[32];      /* v0-v31, each 128-bit */
} aarch64_cpu_state;
```

Rules:

- `x[31]` does not exist. Register encoding `31` means either `xzr`/`wzr`
  (read-as-zero, writes discarded) or `sp`, depending on the instruction —
  a decoder decision that must be resolved through the accessors in §2,
  never by indexing `x[31]`.
- The struct is plain copyable data (snapshot/restore = deep copy). It holds
  no host pointers; every value is a guest value.
- One instance per guest thread of execution. Instances are never shared
  between threads; "clone on fork/exec" copies the whole struct.
- **Reset state:** all fields zero, except `sp` (16-byte aligned top of the
  guest stack), `pc` (guest entry point), and — for a guest function called
  from the host — `x30` set to the return-to-host sentinel (§7.2). Undefined
  registers are zero at entry, never leftover host values, so guest behaviour
  is deterministic.

### 1.1 Register roles (summary)

| Registers | Role |
|---|---|
| `x0-x7` | Integer/pointer arguments 1-8; also integer return values |
| `x8` | Indirect-result (struct-by-value) pointer; see §5.3 |
| `x9-x15` | Caller-saved temporaries |
| `x16-x17` | Intra-procedure-call scratch (IP0/IP1); may be clobbered by call stubs/PLT; caller-saved |
| `x18` | Reserved platform register on Darwin: preserve verbatim, never allocate as a temporary |
| `x19-x28` | Callee-saved general registers |
| `x29` (FP) | Frame pointer; see frame-record rules in §5.4 |
| `x30` (LR) | Link register: return address written by `BL`/`BLR` |
| `sp` | Stack pointer (separate field, grows down) |
| `v0-v7` (`s0-s7`/`d0-d7`/`q0-q7`) | FP/SIMD arguments 1-8; FP/SIMD return values |
| `v8-v15` | Low 64 bits callee-saved; upper 64 bits caller-saved |
| `v16-v31` | Caller-saved |

## 2. W-register aliasing and operand accessors

`w0-w30` are **not separate storage**. `wN` is bits `[31:0]` of `xN`:

- Reading `wN` yields `xN & 0xFFFFFFFF`, zero-extended to 64 bits.
- Writing `wN` zero-extends: `xN = (uint64_t)(uint32_t)value` — upper 32 bits
  are cleared (e.g. writing `w0 = 0` makes `x0 = 0`, even if `x0` previously
  held `0x1_0000_0001`).
- Sign extension into `xN` happens **only** via explicit sign-extend
  instructions (`SXTB/SXTH/SXTW`, `MOV Wd` + `SBFM`, load-sign-extend); a
  plain W write never sign-extends.

```c
static inline uint64_t cpu_get_x(const aarch64_cpu_state *c, unsigned n) {
    return n == 31 ? 0 : c->x[n];               /* xzr */
}
static inline void cpu_set_x(aarch64_cpu_state *c, unsigned n, uint64_t val) {
    if (n != 31) c->x[n] = val;                 /* writes to xzr discarded */
}
static inline uint32_t cpu_get_w(const aarch64_cpu_state *c, unsigned n) {
    return (uint32_t)(n == 31 ? 0 : c->x[n]);   /* wzr reads as 0 */
}
static inline void cpu_set_w(aarch64_cpu_state *c, unsigned n, uint32_t val) {
    if (n != 31) c->x[n] = val;                 /* zero-extends into xN */
}
```

Stack-pointer operand rule: in load/store addressing and in
`ADD/SUB (immediate)` with the stack-pointer variant, encoding `31` denotes
`sp`, not `xzr`. The decoder picks the correct accessor per instruction and
passes an explicit "is `sp`" context; the struct's separate `sp` field is
always the single source of truth.

Vector views follow the same aliasing principle: `bN/hN/sN/dN/qN` are
little-endian views of the same 128 bits in `v[N]`. Whether a narrow write
zeroes the bits above the accessed width is defined per instruction (true
for most scalar FP and many SIMD ops) — the decoder must implement that
instruction's rule, not assume zeroing universally.

## 3. PSTATE / NZCV

`nzcv` stores the four implemented condition-flag bits of `PSTATE`, in their
architectural positions within the `NZCV` register:

| Bit | Name | Meaning |
|---|---|---|
| 31 | N | Negative (result bit 31) / less-than |
| 30 | Z | Zero |
| 29 | C | Carry / not-borrow |
| 28 | V | Signed oVerflow |

Invariants and semantics:

- Only bits `31:28` are ever set; the field is always stored normalized
  (`nzcv & 0x0FFFFFFF == 0`). Any write path (flag-setting arithmetic,
  `MSR NZCV, Xn`, restore) masks with `0xF0000000u`; `MSR NZCV, Xn` takes
  bits `[31:28]` of `Xn` and ignores the rest.
- `MRS Xt, NZCV` / `MRS Xt, APSR_EL0` read back exactly these bits;
  `(nzcv >> 28) & 0xF` is the `N:Z:C:V` nibble used by conditional
  operations. Conditional-execution helpers must use this nibble, not host
  flags.
- Flag-setting instructions (`ADDS/SUBS/ANDS/...`, `CMP/CMN/TST`, etc.)
  update only the flags their definition specifies (e.g. logical shifts set
  C from the shifter carry, V unchanged).
- Other `PSTATE` fields are **not** guest state in this struct and are not
  stored:
  - `DAIF` (bits 9:6: D, A, I, F — debug/async IRQ/FIQ masks) belongs to the
    host OS/interrupt subsystem. Guest EL0 code cannot freely program it.
  - `SPSR_EL1` composite fields (EL, SPSEL, SSBS, PAN, etc.) describe EL1
    state that does not exist for EL0 guest execution.
  - Policy: `MRS/MSR` accesses to any `PSTATE` field other than `NZCV`
    (e.g. `DAIF`, `SPSR_EL1`, `CurrentEL` synthesized as EL0) are routed to
    translator dispatch (emulate-as-zero / trap-and-log per decoder policy)
    and must never corrupt `nzcv`. They must not be half-implemented by
    writing into the `nzcv` field.
- `NZCV` is caller-saved across calls: a guest caller must not rely on it
  surviving a `BL`. The host-call bridge (§7) may therefore clobber guest
  `nzcv` when calling a guest-visible host function, but internal translator
  helpers must save/restore it (§7.3). FP exception flags (`FPSR`) follow
  their own sticky rules (§4).

## 4. FP/SIMD state: `v0-v31`, `fpsr`, `fpcr`

- `v[0..31]` are the 32 architectural 128-bit FP/SIMD registers. Scalar views
  `sN`/`dN`/`hN`/`bN` alias the low lanes (`sN` = `u32[0]`, `dN` = `u64[0]`,
  etc.) on little-endian; `qN` is the full 128 bits.
- SVE/SME scalable vector registers (`z0-z31`, `p0-p15`, `ffr`) are out of
  scope for this struct; encountering SVE execution-mode instructions is a
  decoder-level unsupported-feature error, not a silent truncation to 128 bits.
- `fpsr` (sticky FP exception flags, e.g. IOC/DZC/OFC/UFC/IXC/IDC and QC)
  and `fpcr` (rounding mode, flush-to-zero, default-NaN, trap enables) are
  stored as plain `uint32_t` companion fields — they are **not** `PSTATE`
  bits and must never be packed into `nzcv`. Bit-level definitions are owned
  by the FP-semantics specification; this struct guarantees they exist, are
  zeroed at reset, and are saved/restored around host calls. Because the
  host FP control register is per-thread machine state, before executing
  guest FP the translator/host layer must program its native equivalent
  (rounding mode etc.) from `fpcr` and retain it in `fpsr`, and must restore
  the host's own settings when returning to host code.

## 5. Calling convention: AAPCS64 as used on macOS (Darwin)

This is the function-boundary contract the translator must synthesize and
honor, for both guest-to-guest calls (handled by executing guest code) and
guest-to-host / host-to-guest calls (§7).

### 5.1 Arguments and return values

- **Integer/pointer arguments:** `x0, x1, …, x7` in order (32-bit args in
  `w0…w7`, low half of the register; upper bits are zero on entry for
  conforming callers — callee must not rely on garbage above bit 31 of a
  `w` argument beyond its architectural width).
- **FP/SIMD arguments:** `v0…v7` in order (`s0-s7`, `d0-d7`, or `q0-q7` by
  type). The integer and FP register sequences are numbered independently.
- **Overflow arguments:** once `x0-x7` (integer) or `v0-v7` (FP/SIMD) are
  exhausted, remaining arguments go on the stack at `[sp + 0]` ascending,
  i.e. the first stack argument is at the *current* `sp` at the instant of
  the call. On Darwin, non-variadic stack arguments are packed at their
  natural size and alignment (no forced 8-byte padding beyond natural
  alignment).
- **Return values:** integer/pointer result in `x0` (a 128-bit integer or
  two-register composite returns `x0:x1`); FP/SIMD result in `v0`
  (two-register FP composites in `v0:v1`). Narrow (`w0`) results are read
  from the low 32 bits and zero-extended by the caller-visible accessor
  rules in §2.
- **Large struct results:** for a result too large to return in registers,
  the caller allocates the destination, passes its address in `x8` (this
  does not consume an `x0-x7` slot), the callee writes the result through
  `x8` and returns the same pointer in `x0`.

### 5.2 Caller-saved vs callee-saved

- **Caller-saved (may be clobbered by any call):** `x0-x18` (with `x18`
  reserved-by-value, §1.1), `v0-v7`, `v16-v31`, and bits `[127:64]` of
  `v8-v15`.
- **Callee-saved (a function that modifies them must restore them before
  returning):** `x19-x28`, `x29`, `x30` (if the function overwrites the
  return address), `sp`, and bits `[63:0]` of `v8-v15`.
- `NZCV` is not preserved across a call (§3). `SP` must equal its call-entry
  value at `RET` (modulo the caller's own frame adjustments).

### 5.3 Link register and tail calls

- `BL`/`BLR` write the return address (`pc + 4`) into `x30` and jump; they
  do not adjust `sp`. The callee returns with `RET` (= `BR x30`), which also
  does not adjust `sp`.
- A tail call is a plain `B`/`BR`: `x30` is left untouched and still holds
  the *outer* caller's return address; no frame is required.
- `x30` holds no special "null return" meaning inside guest code; the
  return-to-host sentinel (§7.2) exists only at the outermost guest entry
  created by the host bridge.

### 5.4 Variadic calls (macOS rule — differs from generic AAPCS64)

macOS AAPCS64 diverges from the generic (e.g. Linux) AAPCS64 here; getting
this wrong is the single most common cause of corrupt variadic calls:

- **Named (fixed) arguments before the ellipsis** follow §5.1 normally.
- **Every variadic argument after the ellipsis goes on the stack**, starting
  at `[sp + 0]` at the instant of the call, in ascending order — *even when
  `x1-x7`/`v0-v7` slots remain free*. Variadic arguments never occupy
  registers beyond the named ones. (All of the variadic payload is on the
  stack; there is no register save area and no `x1...`/`v1...` tail.)
- Each scalar variadic argument occupies an 8-byte stack slot (after C
  default promotions: sub-`int` → `int`, `float` → `double`); before
  assigning a variadic argument the next SIMD/FP register number is rounded
  up to a multiple of 8 bytes, and 16-byte types (`__int128`, 128-bit
  vectors) occupy a 16-byte-aligned slot. There is no other padding on
  Darwin stack arguments.
- **`va_list` on macOS arm64 is an alias for `char*`**: it points at the
  first variadic stack slot (the caller's outgoing stack area, seen by the
  callee above its own frame). `va_arg` reads and advances `char*` by the
  slot size/alignment. The generic AAPCS64 `va_list` struct
  (`__stack/__gr_top/__vr_top/__gr_offs/__vr_offs` with a register save
  area) must **not** be synthesized for macOS targets.
- The stack is still 16-byte aligned at the call (§6): the outgoing
  variadic area is padded up to a 16-byte boundary at `sp` by adding frame
  space before `sp` is lowered accordingly.
- Corollary for the translator: when a guest calls a host variadic function
  (e.g. `printf`), the bridge must not place variadic values in argument
  registers "because they are free". Either invoke the host function through
  a correctly typed variadic prototype (letting the host compiler/ABI place
  them), or, for raw hand-marshalled calls, write them to the guest stack
  slots exactly as above (§7.1). Hand-written assembly that puts the second
  `printf` argument in `x1` is Linux-correct and macOS-wrong.

## 6. Stack: alignment, growth, red zone

- The stack grows **down**; `sp` points at the lowest allocated byte.
  Accesses at `[sp]`, `[sp+8]`, … are valid; anything below `sp` is not
  allocated to the running function.
- **16-byte alignment law:** `sp % 16 == 0` at every public boundary:
  immediately before a `BL`/`BLR`/tail-call issues, at guest function entry
  (i.e. just after a `BL` transfers control — `BL` does not move `sp`), when
  the host bridge enters guest code, when the bridge makes a host call, and
  when control returns to the host. Inside a frame, `sp` may sit at
  `8 mod 16` (e.g. after pushing a single 8-byte value) provided it is
  realigned before any nested call. The bridge asserts
  `(sp & 15) == 0` at every boundary crossing and must fix it up (by
  lowering `sp`, never by using red-zone space) when synthesizing a call.
- **No red zone.** There is no reserved scratch area below `sp` on AAPCS64:
  leaf functions and the translator/bridge may not store anything at
  `[sp - k]`. Anything below `sp` belongs to no one — a signal/interrupt or
  a nested call can overwrite it. To use stack scratch, first decrement
  `sp` (keeping the alignment law at call boundaries). In particular, host
  bridges must keep their snapshot/context on host stack or heap, never in
  a supposed guest red zone (§7.1).
- **Frame records (macOS):** non-leaf frames chain through `x29`: after
  `stp x29, x30, [sp, #-16]!; mov x29, sp`, `[x29]` holds the caller's
  saved FP and `[x29+8]` the saved LR. macOS backtraces/unwinding expect a
  valid `x29` chain in non-leaf frames (leaf functions may omit the frame).
  The translator does not invent frames for guest code — guest instructions
  maintain `x29` themselves — but the host bridge must synthesize a valid
  frame (aligned 16-byte pair, previous FP = 0/sentinel) when calling into
  guest code from the host (§7.2).
- The outgoing argument area for a call lives at the *top* of the callee's
  view: arguments already placed at `[sp…]` by the caller must remain
  intact and readable by the callee until it returns, and the callee must
  not overwrite its incoming stack arguments unless the signature allows it.

## 7. Mapping to host calls

Three kinds of crossing exist. They share one core mapping — argument *i*
of integer class ↔ `x[i]`, FP class ↔ `v[i]`, stack overflow ↔ `[sp+offset]`,
result ↔ `x0`/`v0` (pair `x0:x1`/`v0:v1`), struct-result pointer ↔ `x8` —
but differ in what may be clobbered and who owns the state.

### 7.1 Guest → host function (PLT/stub, host-implemented library call, HLE)

Used when guest execution reaches a call target implemented by the host
(e.g. a PLT entry re-targeted to a host function, or an explicitly trapped
helper).

1. **Snapshot** the complete guest state (`x`, `sp`, `pc` = next guest
   instruction, `nzcv`, `fpsr`, `fpcr`, `v`) into bridge-owned storage
   (host stack/heap context — never below guest `sp`, §6).
2. **Marshal arguments** from the snapshot to the host call frame per the
   host ABI: integer args from `x0-x7`, FP/SIMD from `v0-v7`, overflow from
   the guest stack slots at `[sp+…]` preserving offsets/natural alignment,
   indirect-result pointer from `x8`. Register numbers are *semantic*
   (argument index + class); they coincide numerically only if the host ABI
   is the same AAPCS64 — on a different host ABI this table is translated,
   not copied register-for-register. Values that are guest pointers are
   passed as host pointers only under the memory-translation policy (identity
   mapped guest VA or explicitly rebased); the bridge must not hand a raw
   guest VA to host code that will dereference it unless that mapping is
   guaranteed.
3. **Variadic targets:** apply §5.4 — variadic values come from the guest
   stack slots, never from spare `x1-x7`/`v1-v7`; invoke through a variadic
   prototype or place them in the host outgoing stack area accordingly.
4. **Invoke** the host function with the host stack 16-byte aligned per the
   host ABI (its own requirement, independent of the guest's).
5. **Collect results:** host integer return → guest `x0` (pair → `x0:x1`),
   FP return → `v0` (pair → `v0:v1`); for indirect results, the buffer was
   already written through the pointer.
6. **Restore** the snapshot wholesale, then write back *only* the defined
   return locations from step 5. Restoring everything (including
   callee-saved `x19-x29`, low halves of `v8-v15`, `x30`, `sp`, `nzcv`,
   `fpsr`/`fpcr`) makes the bridge immune to however the host function
   clobbered registers, and satisfies the guest-visible contract that
   callee-saved state survives the call.
7. **Resume** guest execution at the saved `pc` (the instruction after the
   guest `BL`), not at any host return address. Guest `sp` and `x30` are
   exactly as restored.

Guest `syscall` traps (`svc`) are a related but distinct crossing: the
trap number and arguments marshalling follow the guest OS syscall ABI
(e.g. macOS `svc #0x80` with the number in `x16`), handled by the syscall
layer; the snapshot/restore discipline above applies unchanged, and `x16`
is restored like every other register.

### 7.2 Host → guest callback (host calls a guest function)

1. Take/reuse the thread's `aarch64_cpu_state`; **zero it** (deterministic
   entry, §1), then load arguments: `x0-x7`, `v0-v7`, overflow arguments
   copied to a freshly allocated outgoing area on the guest stack,
   indirect-result pointer in `x8` if the signature requires it.
2. Set guest `sp` to a 16-byte aligned address with room for the outgoing
   area plus one frame record; build the frame (§6): `x29` points at a
   saved `[prev_fp=0, LR=sentinel]` pair.
3. Set `x30` = return-to-host sentinel (`UINT64_MAX`, a value the dispatch
   loop checks *before* fetch; it is never a mapped guest address) and
   `pc` = guest entry address; `nzcv = fpsr = fpcr = 0`.
4. Run the guest executor until `pc` reaches the sentinel (top-level guest
   `RET` jumps there). Read results from `x0`/`x1`, `v0`/`v1` per the
   signature; for indirect results read through the buffer.
5. Discard the guest state (or re-zero for reuse). The host caller's own
   callee-saved registers were never entrusted to guest state: the executor
   returns through normal host registers and the host ABI's save rules, so
   guest writes to `x19-x28` etc. cannot leak into the host caller.

Limitations to document in code: manufacturing the sentinel value as a
guest branch target is indistinguishable from a real return (accepted; the
sentinel is outside the guest address space and guest code has no legitimate
reason to branch to `UINT64_MAX`).

### 7.3 Internal translator helpers (not guest calls)

Helpers invoked *inside* guest instruction execution (memory slow paths,
soft-float, atomics slow paths, dispatch stubs) are **not** bound by §5.2.
Rule: a helper may clobber any host register, but it must leave the guest
state struct exactly as it found it — save/restore `x`, `v`, `nzcv`,
`fpsr`, `fpcr`, `sp`, `pc` — except for the explicit result locations its
contract writes back into the struct (typically passed as its first host
argument: `&state`). In particular, host flags and host FP control set by a
helper must never leak into guest `nzcv`/`fpsr`/`fpcr`, and vice versa. The
restore-all discipline of §7.1 step 6 is the recommended implementation.

## 8. Boundary invariants (checklist)

- [ ] `x[31]` never stored; `31` resolved to `xzr`/`wzr` or `sp` by decoder context. (§1–2)
- [ ] W writes zero-extend; W reads zero-extend; no accidental sign extension. (§2)
- [ ] `nzcv & 0x0FFFFFFF == 0` always; non-`NZCV` PSTATE accesses never write the field. (§3)
- [ ] `fpsr`/`fpcr` separate from `nzcv`; saved/restored around host calls; host FP control programmed from `fpcr` for guest FP. (§4)
- [ ] Args `x0-x7`/`v0-v7`, overflow at `[sp+0]`; returns `x0`/`v0` (+pairs); large-result pointer in `x8`. (§5.1)
- [ ] Caller-saved set honored; callee-saved `x19-x28`, `x29`, `x30`, `sp`, low `v8-v15` restored by callee/bridge. (§5.2)
- [ ] Variadic (macOS): named args in registers, *all* variadic args on stack in 8-byte (16 for 16-byte types) slots; `va_list` = `char*`; no register save area. (§5.4)
- [ ] `sp % 16 == 0` at entry, before every call, at every host boundary. No bytes below `sp` used as scratch (no red zone). (§6)
- [ ] Host call: snapshot → marshal → invoke → collect → restore-all + returns → resume at saved guest `pc`. Host→guest: zeroed state, sentinel LR, aligned `sp`, valid `x29` frame. (§7)
