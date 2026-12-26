# 06 — MRS/MSR TPIDR_EL0 decode and per-thread TCB page

| | |
|---|---|
| Agent | 06/50 — TPIDR_EL0 / TCB spec |
| Owns | Exact `MRS`/`MSR TPIDR_EL0` decode in the `tl` interpreter, per-thread TCB page allocation/lifecycle, and the stale-`Rt` fix for all other MRS-class reads. **Spec only — no code in this document's diff.** |
| Inputs | `agents-node/11-tls.md` (§1.2, §3.3, §5.4, §5.5, §5.6, §7 item 4, §8 item 6); `agents/03-cpu-state.md` (NZCV invariants); `agents-node/15-abseil-init.md` §5.4 (latent stale-Rt note); `src/tl.c` (`Cpu`, `run_interp`, `run_guest_fn2`, `guest_thread_entry`, `run_mode`, `add_region`); encodings re-verified with `clang -target arm64-apple-darwin` + `llvm-objdump` (§3) |
| Output | Implementable spec: ~80–120 lines in `src/tl.c`. Fixtures in §10 are the acceptance gate. |

**Decision in one paragraph:** add a virtual `uint64_t tpidr` field to `Cpu`
and a `_Thread_local GuestTls*` holding tl's own TCB page VA; allocate one
zeroed, page-aligned, `add_region`ed 4 KiB TCB page *eagerly* on each guest
thread (main thread in `run_mode` before any initializer runs, workers in
`guest_thread_entry` before `run_interp`), with the tl-defined layout of
`agents-node/11-tls.md` §5.4 (`+0` self-pointer, `+8` reserved errno cell,
rest zero). Decode `MRS Xt,TPIDR_EL0` (`0xD53BD040|Rt`) to `cpu.tpidr` and
`MSR TPIDR_EL0,Xt` (`0xD51BD040|Rt`) to `cpu.tpidr = Xt` before the blanket
system-instruction skip; for every other MRS/SYSL read, write a deterministic
value to `Rt` (0, except NZCV which packs the real flags) instead of leaving
the stale register untouched. This is the *complement* in 11-tls §5.6, not
the TLS mechanism: verified there (§1.2), clang never emits TPIDR-relative
access on Mach-O — Darwin `thread_local` goes through `_tlv_bootstrap`
descriptors — so TPIDR emulation alone fixes nothing for node. It exists so
hand asm, `__builtin_thread_pointer()` users, and vendored runtimes inside a
dep stop faulting or silently corrupting memory.

---

## 1. Scope

**In scope**

- `MRS`/`MSR TPIDR_EL0` decode (exact masks, `Rt=31` semantics, flag neutrality).
- Per-thread TCB page: allocation, registration, layout, save/restore across
  every `memset(&cpu)`/`memcpy(&cpu)` site, teardown.
- Stale-`Rt` fix: all other MRS/SYSL destinations get a defined value.
- `MRS`/`MSR NZCV` special case (the one system register whose value tl
  actually statefully tracks, in `Cpu.N/Z/C/V`; see §4.3).

**Out of scope (owned elsewhere, layout reserved here so nothing churns later)**

- Darwin TLV emulation: descriptor scan, `_tlv_bootstrap` interception,
  `__thread_init` running, `__tlv_atexit` drainage — `agents-node/11-tls.md`
  §5.1–§5.3. This spec's `GuestTls` is the same struct 11-tls §5.4 extends
  with `blocks`/`dtors`/`key_values`; only `tcb_va` is defined here.
- `___error` → `tcb+8` redirection, errno sync rule, `pthread_key_*`
  virtualization — 11-tls §5.5. Here `+8` is merely reserved-zero.
- Real values for `CTR_EL0`, `DCZID_EL0`, `CNTFRQ_EL0`, `CNTVCT_EL0`, ID
  registers, `FPCR`/`FPSR`: deterministic 0 now (§9 risk), synthesizing them
  is a separate follow-up.
- The host thread's own TPIDR: the guest register is purely virtual (a field
  in tl's `_Thread_local Cpu` on an x86_64 host process). Guest `MSR` must
  never touch host TLS/libSystem state.
- Any JIT/block-cache backend: it must reuse the named mask constants of §4
  rather than re-deriving them (cf. `agents-next/33`).

## 2. What breaks today

### 2.1 Baseline (HEAD `8147697`)

In `run_interp` (`src/tl.c`, HEAD `:1114-1115`), after the HINT/PAC skip:

```c
/* MRS/MSR/SYS: ignore (register reads as 0) */
if((insn&0xFFC00000)==0xD5000000){ cpu.pc=next; continue; }
```

The comment promises "reads as 0"; the code writes nothing. `Rt` keeps its
previous value — the bug 11-tls §3.3 already catalogued for TPIDR_EL0, and
the latent bug 15-abseil-init §5.4 flags for every other MRS. Consequences
(beyond 11-tls §3.3's table):

| Pattern | Result today |
|---|---|
| `mrs x8, TPIDR_EL0; ldr x,[x8,#off]` | base 0/stale → load from `0x0+off` (unmapped) → exit 139 misattributed as guest null-deref; or, if `x8` held a stale *valid* guest pointer, silent read/write of the wrong page |
| `mrs x8, CTR_EL0; cbz x8, .slow` (feature probe) | stale nonzero → fast path taken on unprobed hardware assumptions; behaviour depends on whatever ran before — nondeterministic across runs/inputs |
| `mrs x0, DCZID_EL0` then loop step derived from it | stale-derived step → `dc zva` over/under-stepping, or loop bound 0 |
| `mrs x?, NZCV` after `cmp` | stale bits instead of live flags → wrong conditional execution, no fault |
| `msr TPIDR_EL0, x` then `mrs` | write dropped, read returns stale/0: set/get asymmetry breaks any guest-managed TLS scheme |
| NZCV flags after TPIDR/other MRS | unaffected (skip touches no flags) — this neutrality is a requirement the fix must preserve (§4.4) |

`Cpu` today (`src/tl.c` `typedef struct{ uint64_t x[31]; uint64_t sp,pc; bool
N,Z,C,V; uint64_t v[32][2]; }`) has no `tpidr` field, and no TCB allocation
exists anywhere.

### 2.2 Working-tree note (discrepancy, flagged not followed)

The uncommitted working tree at spec-writing time contains a concurrent
partial attempt: lazy `calloc(1,4096)` on first TPIDR MRS into a
`_Thread_local unsigned char *tl_tcb_ptr`, MRS-zeroing via `set_reg`, MSR
still dropped. It fixes the stale read but not this spec: heap pointer is
not page-aligned by contract, never `add_region`ed (so `in_regions` does not
recognise it), no self-pointer at `+0`, no `MSR` round-trip, no teardown, and
the page leaks bothering no one only because host threads are never reused.
§5–§6 supersede it; do not land it as-is.

## 3. Exact encodings (assembler-verified)

System-register field order for MRS/MSR-register:
`op0[20:19] : op1[18:16] : CRn[15:12] : CRm[11:8] : op2[7:5]`, `Rt[4:0]`,
with bits `[31:22] = 1101010100` and bit 21 = `L` (1 = MRS/read, 0 = MSR).

TPIDR_EL0 is `S3_3_C13_C0_2` (op0=3, op1=3, CRn=13, CRm=0, op2=2):

| Instruction | Base (Rt=0) | Decode mask | Example (verified bytes) |
|---|---|---|---|
| `MRS Xt, TPIDR_EL0` | `0xD53BD040` | `(insn & 0xFFFFFFE0) == 0xD53BD040` | `mrs x8` = `d53bd048`; `mrs xzr` = `d53bd05f` |
| `MSR TPIDR_EL0, Xt` | `0xD51BD040` | `(insn & 0xFFFFFFE0) == 0xD51BD040` | `msr x9` = `d51bd049`; `msr xzr` = `d51bd05f` |

Bit breakdown (MRS form): `11010101 0011 1011 1101 0000 0100 Rt`.
Leading `1101010100` + `L=1`; `op0=11`; `op1=011`; `CRn=1101` (13);
`CRm=0000`; `op2=010` (2).

**Adjacent non-aliases — a loose mask conflates these; the exact
`0xFFFFFFE0` mask above is mandatory:**

| Register | Encoding | MRS base | Disposition here |
|---|---|---|---|
| TPIDRRO_EL0 (`S3_3_C13_C0_3`, op2=3) | differs only in op2 | `0xD53BD060` | generic 0 (§4.2); MSR dropped (read-only) |
| TPIDR_EL1 (`S3_0_C13_C0_4`) | op1=0, op2=4 | `0xD538D080` | generic 0; MSR dropped — EL0 guest has no EL1 register, and it is *not* an alias for EL0 |
| NZCV (`S3_3_C4_C2_0`) | CRn=4, CRm=2, op2=0 | `0xD53B4200` / MSR `0xD51B4200` | real flags (§4.3) |
| CNTVCT_EL0 / CNTFRQ_EL0 (`S3_3_C14_C0_2` / `_0`) | CRn=14 | `0xD53BE040` / `0xD53BE000` | generic 0 for now (§9) |
| CTR_EL0 / DCZID_EL0 (`S3_3_C0_C0_1` / `_7`) | CRn=0 | `0xD53B0020` / `0xD53B00E0` | generic 0 for now (§9) |
| FPCR / FPSR (`S3_3_C4_C4_0` / `_1`) | CRn=4, CRm=4 | `0xD53B4400` / `0xD53B4420` | generic 0 — tl tracks no `fpsr`/`fpcr` state today (pre-existing gap, not this spec) |

## 4. Decode in `run_interp`

### 4.1 Placement and class masks

Insert inside the existing system-space branch, before its `cpu.pc=next`:

```c
if((insn&0xFFC00000)==0xD5000000){          /* D5 system space (unchanged) */
    uint32_t rt = insn & 31;
    if((insn&0xFFFFFFE0)==0xD53BD040){      /* MRS Xt, TPIDR_EL0 */
        set_reg(rt,1,0,cpu.tpidr);          /* Rt=31: discard, SP untouched */
        /* one-shot trace (§8) */
    } else if((insn&0xFFFFFFE0)==0xD51BD040){ /* MSR TPIDR_EL0, Xt */
        cpu.tpidr = rt==31 ? 0 : cpu.x[rt]; /* source XZR reads 0 */
    } else if((insn&0xFFE00000)==0xD5200000){ /* MRS / SYSL: Rt is a destination */
        uint64_t v = 0;
        if((insn&0xFFFFFFE0)==0xD53B4200)   /* MRS Xt, NZCV */
            v = ((uint64_t)cpu.N<<31)|((uint64_t)cpu.Z<<30)
              | ((uint64_t)cpu.C<<29)|((uint64_t)cpu.V<<28);
        set_reg(rt,1,0,v);
    } else if((insn&0xFFFFFFE0)==0xD51B4200){ /* MSR NZCV, Xt */
        uint64_t v = rt==31 ? 0 : cpu.x[rt];
        cpu.N=(v>>31)&1; cpu.Z=(v>>30)&1; cpu.C=(v>>29)&1; cpu.V=(v>>28)&1;
    }
    /* else: MSR-register (other), MSR-imm, SYS, DC/AT/TLBI/IC — no guest
       destination register; leave regs and flags untouched. */
    cpu.pc=next; continue;
}
```

### 4.2 Why the generic-MRS mask is `0xFFE… == 0xD5200000`

Bit 21 (`L`) separates read-destination forms (`MRS`, and `SYSL` which also
writes `Rt` — verified: `sysl x3,#3,c13,c0,#2` = `d52bd043`, matching the
`0xD5200000` mask) from source/no-destination forms (`MSR` register,
`MSR` imm, `SYS`, `DC`/`AT`/`TLBI`/`IC`, where bits `[4:0]` are a *source*
register or opcode bits — e.g. `sys #3,c7,c0,#2,x0` = `d50b7040`,
`dc zva,x0` = `d50b7420`). Zeroing `Rt` in the L=0 half would corrupt a live
source operand; the current code's sin is only on the L=1 half. The TPIDR
and NZCV checks must precede the generic branch; TPIDRR0_EL0 and
TPIDR_EL1 fall into it and return 0 — correct, they are not EL0's TPIDR.

### 4.3 NZCV special case (included, deliberately)

Zeroing NZCV would replace one wrong value (stale) with another *newly
deterministic* wrong value for the one register whose true value tl owns.
Pack/unpack against `Cpu.N/Z/C/V` is four lines, and `agents/03-cpu-state.md`
already mandates: only bits `[31:28]` are meaningful, stored normalized,
`MRS NZCV` reads back exactly those bits. MSR NZCV ignores bits `[27:0]`
and reads XZR-sourced `Rt=31` as 0.

### 4.4 `Rt=31` and flag rules (normative)

- MRS destination `Rt=31` is XZR: discard. `set_reg(rt,1,0,…)` already does
  exactly this (`use_sp=0`); never pass `use_sp=1` — SP is not involved here.
- MSR source `Rt=31` reads as 0, *not* SP: `rt==31 ? 0 : cpu.x[rt]`
  (equivalently `get_reg(rt,1,0)`).
- TPIDR paths and the generic-zero path must not touch `N/Z/C/V`
  (architecturally neither MRS nor MSR sets flags; preserves today's one
  correct property, §2.1). Only the NZCV paths read/write flags, by design.
- The whole block sits after the HINT/PAC skip and before SVC handling,
  exactly where the blanket skip is today — no reordering side effects.

## 5. State: `Cpu.tpidr` vs tl's TCB pointer

Two distinct values; conflating them breaks a case each way:

| Value | Owner | Set by | Read by |
|---|---|---|---|
| `GuestTls.tcb_va` (`_Thread_local GuestTls *g_guest_tls`) | tl | eager allocation (§6) | tl internals: 11-tls errno cell (`___error` → `tcb_va+8`), teardown `munmap`, fallback reinstall in `run_guest_fn2` |
| `cpu.tpidr` (new `Cpu` field) | guest-visible register image | initialised to `tcb_va` at thread entry; thereafter *only* guest `MSR TPIDR_EL0` (§4.1) and the save/restore rules of §7 | `MRS TPIDR_EL0` |

```c
typedef struct GuestTls {
    uint64_t tcb_va;   /* tl-owned TCB page VA; immutable per guest thread */
    /* 11-tls §5.4 adds: blocks, dtors, key_values, key_dtors */
} GuestTls;
static _Thread_local GuestTls *g_guest_tls = NULL;
```

Rules:

- Guest `MSR TPIDR_EL0, x` to a guest-allocated buffer must round-trip:
  later MRS returns that buffer, `[tpidr+off]` accesses hit guest memory.
  (MRS reading `tcb_va` directly would lose it — 11-tls §3.3, MSR row.)
- tl internals must never follow a guest-redirected `cpu.tpidr` for errno or
  teardown — they use `g_guest_tls->tcb_va`, immune to guest `MSR`.
  Guest redirection is guest-visible behaviour, not a tl escape hatch.
- After a guest `MSR TPIDR_EL0, xzr`, MRS returns 0 and guest derefs fault
  loudly through the normal `rd_mem`/`wr_mem` path (exit 139). That is the
  architecturally correct outcome; tl does not police the pointer.

## 6. TCB page allocation and lifecycle

### 6.1 Allocation (eager, `mmap`, registered)

```c
#define TL_TCB_SIZE 0x1000
static GuestTls *tl_tcb_alloc(void){          /* idempotent per thread */
    if(g_guest_tls) return g_guest_tls;
    unsigned char *p = mmap(NULL,TL_TCB_SIZE,PROT_READ|PROT_WRITE,
                            MAP_ANON|MAP_PRIVATE,-1,0);
    if(p==MAP_FAILED){ fprintf(stderr,"tl-run: TCB mmap failed\n"); exit(126); }
    GuestTls *tc = calloc(1,sizeof(*tc));
    if(!tc){ munmap(p,TL_TCB_SIZE); fprintf(stderr,"tl-run: TCB alloc failed\n"); exit(126); }
    tc->tcb_va = (uint64_t)(uintptr_t)p;
    *(uint64_t*)(void*)p = tc->tcb_va;        /* +0x00 self-pointer (11-tls §5.4) */
    /* +0x08 errno cell and +0x10.. reserved: MAP_ANON zero-fill suffices */
    add_region(tc->tcb_va, tc->tcb_va+TL_TCB_SIZE);
    if(!in_regions(tc->tcb_va,TL_TCB_SIZE)){  /* registry full etc. (see §9) */
        fprintf(stderr,"tl-run: TCB page %#llx not registered\n",(ull)tc->tcb_va); exit(126);
    }
    g_guest_tls = tc;
    cpu.tpidr = tc->tcb_va;
    return tc;
}
```

(`ull` = the file's existing `(unsigned long long)` cast idiom; shown
abbreviated.) `mmap` not heap `calloc` because: guaranteed page alignment
(guest code may rely on `[TPIDR]` alignment/page masking), `add_region`
registration so `in_regions`/`mem_ok` recognise it instead of treating it
as a stray host pointer, and `munmap`+`remove_region_range` teardown symmetric
with guest stacks. The host VA *is* the guest VA — same identity model as
guest stacks, the handler stack, and 11-tls §5.3 TLS blocks. Allocation
failure is fatal (126, the interpreter's existing "cannot proceed" code);
returning a 0 TCB to the guest would recreate §2.1's misattributed fault.

**Eager, not lazy-in-MRS:** allocation happens before any guest instruction
can execute on the thread, so MRS never needs an allocating slow path in the
hot loop, and dep/main initializers (which may MRS TPIDR before `main`)
already see a valid TCB. A lazy fallback exists only for the
`run_guest_fn2` reinstall rule (§7), not as the primary path.

### 6.2 Allocation points

| Thread | Where (symbolic anchor) | Ordering constraint |
|---|---|---|
| Main | `run_mode`, immediately after its `memset(&cpu,0,…)` that sets `sp/pc/x0..x3` | before the initializer loops (`run_interp` per dep/main init) and before entry `run_interp` |
| Guest worker | `guest_thread_entry`, immediately after its `memset(&cpu,0,…)` | before `run_interp()` on `ctx->guest_start` |

### 6.3 Layout (tl-defined, disclosed — never dyld's)

| Offset | Contents |
|---|---|
| `+0x00` | self-pointer: the TCB VA itself (`[TPIDR_EL0]` yields the TCB pointer — the one convention guest asm universally expects) |
| `+0x08` | guest `errno` cell, `int32`, zero — reserved for 11-tls §5.5 (`___error` returns `tcb_va+8`); not wired by this spec |
| `+0x10 … +0xFFF` | reserved zero (future: 11-tls block-pointer table for asm fast paths) |

Size is one page for MVP, behind the single `TL_TCB_SIZE` constant; growing
it later must not move `+0`/`+8`. Guest code dereferencing dyld-private
pthread offsets through TPIDR reads zeros (in-page) or faults (past-page) —
accepted: tl loads no dyld/libSystem guest code that needs that layout
(11-tls §4 invariant 5), and the §8 trace says so out loud.

### 6.4 Teardown

```c
static void tl_tcb_free(void){
    if(!g_guest_tls) return;
    remove_region_range(g_guest_tls->tcb_va, g_guest_tls->tcb_va+TL_TCB_SIZE);
    munmap((void*)(uintptr_t)g_guest_tls->tcb_va, TL_TCB_SIZE);
    free(g_guest_tls); g_guest_tls=NULL; cpu.tpidr=0;
}
```

- **Guest worker:** after `run_interp` returns *and* after 11-tls thread
  destructor drainage (`drain_tlv_dtors` when it lands — dtors legitimately
  MRS/store via TPIDR, so the page must outlive them), before the stack
  `munmap` in `guest_thread_entry`. Capture `ctx->retval` first (unaffected).
- **Main:** after the final `run_interp` and `drain_atexit_filtered(0)`,
  before returning the exit code. Process-lifetime leak would be harmless
  here, but symmetric teardown keeps re-entrant test harnesses honest.
- **Dependency:** `remove_region_range` (11-tls §5.5 already requires it;
  HEAD's `add_region` only appends). If it has not landed when this spec is
  implemented, *leak* page+region rather than `munmap` leaving a stale
  region that falsely validates a reused VA — strict placeholder:
  `#ifndef` the free away, TODO(11-tls).
- **Known leak:** guest `pthread_exit` is intercepted by a host
  `pthread_exit()` call that never returns through `guest_thread_entry`, so
  that thread's TCB (and stack) leaks. Acceptable MVP divergence, same
  class as 11-tls §7.5 (fork); fix via `pthread_cleanup_push`, out of scope.
  Fork inherits the surviving thread's mapping COW — no special handling.

## 7. Save/restore audit (`memset`/`memcpy` sites)

Adding `tpidr` to `Cpu` makes whole-struct `memcpy` save/restore free — and
makes every `memset(&cpu,0,…)` a TCB wipe that must be repaired. Audit
(found by `grep -n 'memset(&cpu\|memcpy(&cpu\|memcpy(&saved' src/tl.c` at
implementation time; re-grep then, this table is the checklist):

| Site | Rule |
|---|---|
| `run_guest_fn2` (qsort comparators, atexit handlers, 11-tls init funcs/dtors) | After its `memset(&cpu,0,…)` and stack/pc setup, reinstall per the pseudocode below — the *caller's current* guest TPIDR (may differ from `tcb_va` after a guest `MSR`). The closing `memcpy(&cpu,&saved,…)` restores the caller wholesale, as it does for all registers. |
| Initializer save/restore in `run_mode` (`saved` around per-init `run_interp`, no memset) | Nothing to do — whole-struct `memcpy` carries `tpidr`. This is precisely why `tpidr` belongs in `Cpu`, not only in `GuestTls`. |
| `guest_thread_entry` memset | `tl_tcb_alloc()` right after (§6.2). |
| `run_mode` entry memset | `tl_tcb_alloc()` right after (§6.2). |
| Any other site found by the re-grep | Same pattern: reinstall the saved guest TPIDR post-memset if tl has a TCB for this thread, else allocate. No site may run guest code with `cpu.tpidr` accidentally zeroed *unless* the guest itself zeroed it. |

Subtlety in the `run_guest_fn2` rule: if the guest `MSR`s TPIDR to 0 and
then calls a host function that callbacks guest code, the callback must see
0 (faithful), not a shiny new TCB. The distinguishing test is therefore
`g_guest_tls != NULL` (tl has a TCB for this thread) → reinstall
`saved.tpidr` verbatim, even if 0; only `g_guest_tls == NULL` triggers
allocation. Pseudocode:

```c
memset(&cpu,0,sizeof(cpu)); cpu.sp=…; cpu.pc=fn; …
if(g_guest_tls) cpu.tpidr = saved.tpidr;
else            cpu.tpidr = tl_tcb_alloc()->tcb_va;
```

## 8. Trace and error policy

- One-shot per guest thread, under `g_trace_imports` (`TL_TRACE_IMPORTS=1`),
  on first TPIDR MRS or MSR (whichever comes first), `_Thread_local int`
  latch cleared at allocation:
  `tl-run: guest TPIDR_EL0 access at pc=%#llx: tl TCB %#llx (not dyld layout)\n`
  (11-tls §5.6 wording.) No per-instruction logging — feature probes would spam.
- Generic MRS-zero path: silent. The existing `g_trace` per-instruction dump
  already shows the opcode when wanted.
- Allocation/registration failure: `fprintf` + `exit(126)` (§6.1). Never a
  0 return to guest code, never a guest-visible fault for a tl-internal failure.

## 9. Risks and conscious divergences

1. **Region registry capacity.** At HEAD `MAX_REGIONS` is 256 and
   `add_region` *silently drops* overflow — a dropped TCB would be
   unregistered guest memory. §6.1's post-registration `in_regions` check
   turns that into a loud fatal; the durable fix (raise cap, add
   `remove_region_range`) is owned by 11-tls §5.5/§7.4 and is a prerequisite
   for node-scale thread counts, coordinated there, not duplicated here.
2. **Zero is deterministic, not correct, for ID/time registers.** Code that
   divides by `CTR_EL0` cache-line size or spins on `CNTVCT_EL0` advancing
   will misbehave differently (possibly worse) than with stale garbage —
   but stale garbage is nondeterministically wrong, which is worse, and
   15-abseil-init §5.4 already accepted zero as the interim policy.
   Synthesizing `CTR_EL0`/`DCZID_EL0`/`CNTFRQ_EL0` (host-derived constants)
   and a real `CNTVCT_EL0` (`mach_absolute_time` scaled) is a named
   follow-up, triggered by a fixture that actually reads them.
3. **dyld-layout expectations** via TPIDR (vendored sanitizers, hand asm
   poking pthread-private offsets): zeros/faults + trace line (§6.3, §8).
   If a dep fixture surprises us there, it fails loudly — revisit with a
   fixture, do not preemptively emulate dyld.
4. **PAC-carrying TPIDR values:** guest `MSR` may store a signed pointer;
   tl stores it verbatim and MRS returns it verbatim. Following it for
   loads goes through the normal `rd_mem` path (existing `strip_pac`
   conventions apply to *code* pointers, not data — no stripping here).

## 10. Verification

New fixture(s) under `tests-src/` (built by `make guest-tests`, run by
`make test`), hand asm via `__asm__` volatile or a `.s` file in the style of
11-tls §8 item 6, expanded into the regressions this spec actually changes:

1. **TPIDR round-trip:** preset `x8` to a sentinel; `mrs x8,TPIDR_EL0`;
   assert `x8 != 0`, `ldr x9,[x8]` equals `x8` (self-pointer, §6.3),
   `str/ldr` magic at `[x8,#8]` round-trips; `msr TPIDR_EL0,x_buf` (guest
   buffer) then `mrs` returns `x_buf`; `msr TPIDR_EL0,xzr` then `mrs`
   returns 0 (restore saved value before proceeding); `mrs xzr,…` discards
   and leaves SP unchanged. Assert encoded bytes `d53bd040|Rt` /
   `d51bd040|Rt` in the fixture object (`llvm-objdump -d`).
2. **Stale-Rt regression (the §2 bug):** set a nonzero sentinel in `x8`,
   execute `mrs x8,CTR_EL0` (`d53b0020`), `mrs x8,DCZID_EL0`, and
   `sysl x8,#3,c13,c0,#2` (`d52bd048`); assert `x8==0` after each. Fails on
   HEAD (sentinel retained), passes after §4.
3. **Source preservation:** set `x0` to a valid guest pointer, execute
   `sys #3,c7,c0,#2,x0` (`d50b7040`) / `dc zva,x0` (`d50b7420`); assert `x0`
   unchanged (L=0 half must not be zeroed, §4.2).
4. **NZCV:** `cmp x1,x1` (Z=1) → `mrs x0,NZCV` has bit 30 set, bits 31/29/28
   clear; `msr NZCV,x0` with a crafted nibble → following `b.eq`/`b.mi`
   take the crafted path. Then TPIDR MRS+MSR between `cmp` and the branch:
   flags unchanged (§4.4).
5. **Two-thread isolation:** main + one `pthread_create` worker; each stores
   distinct magic at `[tpidr,#0x10]`, `join`, main asserts its own magic
   intact and the two TCB VAs differ (catches any static/shared TCB).
6. **Callback preservation:** guest `MSR`s TPIDR to its buffer, calls
   `qsort` with a guest comparator (existing `run_guest_fn2` path) whose
   first act is `mrs` TPIDR; comparator asserts it equals the buffer;
   after return, guest `mrs` still equals the buffer (§7 row 1). Plus a
   main-image initializer (`__attribute__((constructor))` or
   `__mod_init_func`) that MRSs TPIDR before `main` and records nonzero.
7. **Trace:** one run with `TL_TRACE_IMPORTS=1` shows exactly one
   `guest TPIDR_EL0 access … (not dyld layout)` line per guest thread.
8. **Suite:** `make test` green (hello/fib/args/malloc/float/neon/thread).

Acceptance for node purposes additionally requires 11-tls §8 items 1–5, 7 —
this spec's fixture 6 is the seam that proves its TCB survives into the
`_tlv_bootstrap` init-func calls that design depends on.

## 11. Implementation checklist

1. `Cpu`: add `uint64_t tpidr;` (near `sp,pc`). `GuestTls`/`g_guest_tls`,
   `tl_tcb_alloc`/`tl_tcb_free` per §5–§6 (near the region registry / `Cpu`
   definition so `add_region`/`in_regions` are visible).
2. `run_interp`: replace the blanket-skip body with §4.1 (keep the outer
   `0xFFC00000` test and placement).
3. Call sites: `run_mode` entry, `guest_thread_entry` (§6.2, §6.4 — worker
   teardown after 11-tls dtor drain when present, else after `run_interp`).
4. `run_guest_fn2`: reinstall rule (§7). Re-grep all `memset(&cpu)`/
   `memcpy(&cpu` sites and tick off §7's table in the PR.
5. Region registry: land or stub `remove_region_range` per §6.4's
   leak-don't-stale rule; keep the `in_regions` assertion in `tl_tcb_alloc`.
6. Fixtures §10.1–§10.7 + `make test`.

No changes to `src/host_call.s`, import resolution, or the loader. Estimated
diff: ~40 lines state+allocation, ~15 decode, ~10 call-site wiring, fixtures.
