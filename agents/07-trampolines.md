# 07 — Guest Stub / Trampoline Pages (v1)

Design for imported-function stubs: every imported function symbol gets
a guest address on a dedicated stub page; when the interpreter's guest
PC reaches it, the interpreter marshals guest registers/stack to the
real host function (resolved with `dlsym`), calls it natively, puts
the result in guest `x0`, and resumes at guest `x30`. Header contract:
`TranslationLayer/src/trampoline.h`. The host-call assembly gate and
its `.S` file are a follow-up; this document fixes the interface they
must satisfy.

Out of scope here: loader/binding mechanics (which symbols are
functions vs data, GOT contents — agent for the loader), interpreter
fetch/decode core, instruction semantics, callbacks from host into
guest (see §8), and FP/SIMD + struct-by-value conversion (§7).

## 1. Shape of the solution

```
guest code:  bl  <stub addr>            ; x30 = next guest insn
                    |
interpreter: lookup_pc(pc) in stub range? --no--> decode/execute insn
                    | yes, slot-aligned
dispatch(idx): resolve host fn (cached, dlsym)
               marshal: x0-x7, x8, stack window [guest sp ..]
               call host fn on the HOST stack via tl_host_call_gate()
               guest x0 := host x0          ("rax -> x0")
               guest pc := guest x30        (continue interpretation)
```

Two principles:

1. **Stubs are addresses, not code the interpreter executes.** The
   slot bytes exist only as a deterministic trap if anything ever
   executes them (debugger, a missed range check). PC-range detection
   (§4) is the mechanism; there is no per-call patching of code, so
   there is no icache-flush, W^X, or write-race story (contrast dyld
   lazy binding, which patches `__la_symbol_ptr`).
2. **Blind forwarding for v1.** Without signatures the translator
   cannot do typed marshaling. It forwards the integer register file
   and a bounded stack window verbatim (§6), which is exactly correct
   when guest and host share the Darwin arm64 ABI (Mach-O guest on
   macOS host) and for the common ELF cases listed in §6.3. Everything
   that needs a signature (FP/SIMD, structs, unknown variadics) is
   flagged on the entry and deferred, never silently half-converted.

## 2. Stub page layout and allocation

One contiguous reservation per loaded image, allocated once at load
time (the loader knows the imported-function count before execution
starts) and never grown while guest code runs.

| Item | Value |
|---|---|
| Slot size | 16 bytes (4 AArch64 words), function pointers are slot starts |
| Page size | `sysconf(_SC_PAGESIZE)` at create time — 16 KiB on macOS arm64, *not* assumed 4 KiB (= 1024 slots/page there) |
| Mapping | `mmap(..., PROT_READ\|PROT_EXEC, MAP_ANON\|MAP_PRIVATE, -1, 0)`, hint address from the loader if it needs the stub VA inside the guest address plan |
| Fill | done while `PROT_READ\|PROT_WRITE`, then `mprotect(RX)`, then `__builtin___clear_cache()` (bytes are never executed by the interpreter, but a debugger/ad-hoc execution must not see stale icache) |
| Capacity | `ceil(count * 16 / page_size)` pages, preallocated in `tl_trampoline_table_create(expected_imports)` |
| v1 cap | 65 535 imported functions (`TL_TRAMPOLINE_MAX_ENTRIES`), set by the slot encoding below |

Slot `i` at `stub_base + i*16`:

```
+0  BRK #i[15:0]     0xD4200000 | ((i & 0xFFFF) << 5)   ; trap if executed
+4  UDF #0           0x00000000
+8  UDF #0           0x00000000
+12 UDF #0           0x00000000
```

The slot index is recovered from `(pc - stub_base) / 16`, never from
the bytes; `BRK` is defence-in-depth so stray execution faults loudly
(BRK in the interpreter is an error, not a silent fall-through).

Guest writes to the page fault (RX, private). A guest that tries to
overwrite a stub is a corrupt guest; there is no legitimate write
path. Multiple images ⇒ one table each; tables are independent
(`stub_base` ranges must not overlap — the loader/mmap guarantees it).

## 3. Symbol → guest address assignment (loader contract)

The loader calls, during load and before any guest thread starts:

```c
addr = tl_trampoline_add(table, library, symbol, flags, origin,
                         n_fixed_args, stack_bytes);
```

and binds `addr` everywhere the guest expects that function symbol:
Mach-O `__stubs` targets / GOT (`__got`, `__la_symbol_ptr` slots),
ELF `JUMP_SLOT`/PLT relocations, and any address-taken occurrence
(`&printf` stored in data, compared, passed to callbacks registered
by the guest). Consequences the loader must honour:

- **Function symbols only.** Data symbols (objects, class refs,
  constants such as `errno` location) are bound directly to a host
  address and never enter this table. The loader decides by symbol
  type/section, defaulting to "function" when unsure.
- **One slot per distinct imported symbol** as the loader enumerates
  it (per image). Two images importing `printf` get two slots on
  their own tables pointing at the same host function after
  resolution — harmless, and keeps traces image-accurate.
- `symbol` is stored verbatim (Mach-O keeps its leading `_`);
  stripping happens at resolution (§5). `library` is the originating
  dylib path/ordinal name if known, else `NULL` — a resolution hint,
  not a requirement.
- Flags set here: `TL_FLAG_VARIADIC_ALALVE0`, `TL_FLAG_WEAK`,
  `TL_FLAG_FP_SIMD_DEFERRED`, `TL_FLAG_STRUCT_DEFERRED` (§6–§7);
  `origin` is per-binary (`TL_ORIGIN_DARWIN_AAPCS` for Mach-O,
  `TL_ORIGIN_SYSV_AAPCS64` for ELF); `n_fixed_args` /
  `stack_bytes` come from the loader's known-signature table when it
  has one, else `TL_NFIXED_UNKNOWN` / `0`.
- After the last `add()`, the table is frozen: `count` and every
  entry field except the resolution pair (§5) are immutable for the
  life of the table. `add()` on a full table returns `0`.

## 4. Detection in the interpreter loop

Before fetch/decode of each step:

```c
size_t idx;
int r = tl_trampoline_lookup_pc(table, cpu->pc, &idx);
if (r > 0) {                 /* aligned slot */
    tl_trampoline_dispatch(table, cpu, idx);   /* sets cpu->pc = x30 */
    continue;                /* do NOT advance pc by 4 */
} else if (r < 0) {
    fatal("pc 0x%lx inside stub page but not slot-aligned");
}
```

`lookup_pc` is two compares against `[stub_base, stub_base+stub_bytes)`
plus an alignment test — cheap enough per step, and the interpreter
should treat the table pointer/range as loop-invariant.

Mid-slot PC (slot+4/+8/+12) is a guest bug (branch into the middle of
an imported function that does not exist): hard fatal with the PC in
the diagnostic, not a dispatch. A *tail call* (`b stub`, x30 still
holding the original caller's return) works unchanged: dispatch
returns to `x30`, which is the original caller, not the instruction
after any `bl`.

## 5. Host resolution: dlsym, cached

`tl_trampoline_resolve(table, idx)` — lazy on first hit (matching the
CLI's once-per-resolution import trace), or eagerly for all entries
with `tl_trampoline_resolve_all()` if the loader wants load-time
failure reporting instead.

Lookup order for a symbol stored as, e.g. `_printf` or
`__open$UNIX2003`:

1. `dlsym(RTLD_DEFAULT, name)` with one leading `_` stripped
   (`printf`). `RTLD_DEFAULT` covers everything already loaded into
   the host process — above all libSystem, which is always linked,
   so `printf`, `malloc`, `open`, … resolve here with no explicit
   `dlopen("/usr/lib/libSystem.B.dylib")`.
2. Retry with any `$...` version suffix removed (`__open$UNIX2003`
   → strip `_` → `__open$UNIX2003` misses → `__open` hits; then the
   un-suffixed public names follow from the loader's table if needed).
3. If still missing and `entry->library` is known, `dlopen` that
   library (`RTLD_NOW | RTLD_LOCAL`, handle cached per table) and
   `dlsym` in it. This is the escape hatch for non-libSystem imports
   (frameworks the host process lazily loaded); the common case must
   never reach it.
4. Still NULL ⇒ state `FAILED` (cached, see below).

Caching and publication: `entry->host_fn` is `_Atomic(void *)`,
`entry->state` is `_Atomic int`. First caller resolves under
`table->lock`, then publishes with release semantics and unlocks;
later callers take the acquire fast path and skip the lock entirely
(double-checked locking). Failure is cached identically — we do not
re-run `dlsym` per call just to re-report the same missing symbol.

Failure handling at dispatch:

| Case | Behaviour |
|---|---|
| Unresolved, strong import | `TL_DISPATCH_UNRESOLVED`; interpreter aborts the guest with one diagnostic line (`tl-run: unresolved import: <library> <symbol>`, exit 1 per CLI design). Never call through NULL. |
| Unresolved, `TL_FLAG_WEAK` | Write `guest x0 = 0`, `pc = x30`, continue (weak-function-address idiom). |
| `dlsym` races from N guest threads | Serialised by `table->lock` during resolution only (§8). |

## 6. Marshaling

All register/stack movement happens inside the assembly gate
`tl_host_call_gate(host_fn, cpu, entry)` (`trampoline.h` declares the
contract; the `.S` implementation is a follow-up file). C code never
casts `host_fn` to a guessed prototype — that is precisely what
cannot express stack arguments or variadics.

### 6.1 Non-variadic integer path (v1 core)

1. **Registers:** host `x0..x7` := guest `x0..x7`, verbatim.
   Also `x8` := guest `x8` (AAPCS64/Darwin indirect-result register;
   passing it through costs nothing and keeps small struct-returning
   callees working under blind forwarding, cf. §7).
2. **Stack arguments:** copy a *window* of bytes from guest `[sp]`
   upward into a freshly built, 16-byte-aligned host outgoing area at
   the new host `sp`:

   ```
   window = entry->stack_bytes            if known (>0)
          = TL_STACK_WINDOW_VARIADIC (512) if known-variadic
          = TL_STACK_WINDOW_DEFAULT (256)  otherwise
   window rounded up to 16, capped at TL_STACK_WINDOW_MAX (4096)
   ```

   Bytes *below* guest `sp` (the 128-byte Darwin red zone) are never
   read — stack args live at `[sp], [sp+8], …`. The host callee runs
   on the **host** stack, never on the guest stack: pushing host
   frames onto guest memory would trample the red zone, depend on
   guest stack headroom, and mix two stacks' unwinding.
3. **Call:** `blr host_fn` from the gate, with the gate's own frame
   preserving the interpreter's host callee-saved registers
   (`x19–x28`, `x29`, `x30`) so the interpreter loop resumes intact.
4. **Return:** host `x0` (the value generically called `rax`) →
   `guest x0`. Only `x0` is written back in v1: `x1–x7`, `x9+`, and
   `v0` are caller-clobbered under both ABIs, so a guest cannot rely
   on them surviving a call; leaving the guest copies untouched is
   legal and simpler. (Capturing `x1`/`d0` comes with signatures, §7.)
5. **Resume:** `guest pc := guest x30`. The gate uses the *host* LR
   on the host stack, so guest `x30` is read, never disturbed.
   Callee-saved guest registers (`x19–x28`, `x29`), guest `sp`, and
   all other guest state are untouched by construction: the host
   callee preserves its own callees-saved set, and the gate only ever
   read the guest register array.

Blind-window risk, stated plainly: with no signature, 256 bytes from
`[sp]` upward might in principle cross the top guard of a tiny guest
stack in a pathological initial-frame call, and certainly wastes a
`memcpy` per call. v1 accepts this; a known `stack_bytes` (loader
signature table) shrinks the window to the exact need, and the
constant is the knob if profiling says otherwise.

### 6.2 Variadic calls and the `ALALVE0` marker

The real Darwin arm64 rule (this is the fact the marker names):
**every variadic argument is passed on the stack in 8-byte slots**,
while named arguments use `x0–x7`/`v0–v7` normally; `va_list` is a
plain `char *` walking that stack area. Standard AAPCS64 (Linux/ELF)
instead continues variadic arguments in the remaining registers.

`TL_MARKER_ALALVE0` (`0x00414C414C564530`, ASCII `"ALALVE0"`) is a
**TranslationLayer-internal tag**: the loader sets
`entry->variadic_marker = TL_MARKER_ALALVE0` (and
`TL_FLAG_VARIADIC_ALALVE0`) for symbols it knows are variadic, and
the dispatcher/gate select the variadic path by comparing the field.
Darwin's ABI itself has no marker of this name, and no x86-style
register-count convention (`AL`) exists on arm64; the marker is
never placed in any register or stack slot the host callee reads.

What the variadic path does, by guest origin:

- **Darwin (Mach-O) guest:** the guest caller already obeyed the
  Darwin rule — named args in registers, variadic args in 8-byte
  stack slots at `[sp + fixed_stack_bytes …]`. The blind copy of
  §6.1 is therefore already correct; the variadic path only widens
  the window (`TL_STACK_WINDOW_VARIADIC`) so long `printf`/`NSLog`
  -style argument lists fit. Do *not* also spill `x[n_fixed..7]`:
  for a Darwin caller those registers hold stale garbage, and
  duplicating them would corrupt the stack layout.
- **SysV AAPCS64 (ELF) guest:** the gate must *convert*: host stack
  layout = [fixed stack-overflow args copied from guest `[sp]`]
  ++ [`x[n_fixed..x7]` re-spilled as consecutive 8-byte stack slots]
  ++ [guest stack variadic overflow after the fixed bytes]. This
  needs `n_fixed_args` from the loader's table for the
  known variadic family, e.g. `printf`/`syslog`/`execl` (1),
  `fprintf`/`sprintf`/`open`/`fcntl`/`ioctl` (2), `snprintf` (3),
  `dprintf` (2), `openat` (3). Extra trailing slots are harmless:
  the callee's `va_list` only advances as far as its format/type
  actually reads. FP variadic args (promoted `double`s in `v0..`)
  are deferred with §7.
- **SysV guest + unknown variadic symbol** (`n_fixed_args ==
  TL_NFIXED_UNKNOWN`): `TL_DISPATCH_UNSUPPORTED` → fatal diagnostic
  naming the symbol. Mis-calling a variadic function produces
  garbage output that looks like success; refusing is correct.

Stack *packing* caveat (both origins): Darwin packs sub-8-byte stack
arguments at natural size/alignment where SysV AAPCS64 widens to
8 bytes. Blind copy assumes Darwin guests (correct) or all-8-byte
stack args (the libSystem norm: pointers/`long`s). Prototyped
sub-word stack args from ELF guests are a §7 signature-era fix.

### 6.3 `errno`

After the host call the gate saves the interpreter's own `errno`,
and, if the loader bound `table->guest_errno_ptr`, copies the host
callee's `errno` there so guest code reading its `errno` variable
sees the host call's result. If no guest errno slot is bound, the
host value is simply left in host TLS and the interpreter's errno is
restored around it, so translator diagnostics never observe guest
call failure artifacts. (Thread-local in both worlds; §8.)

## 7. Deferred in v1: FP/SIMD and structs-by-value

Entries for symbols known to take/return FP, SIMD, or by-value
structs get `TL_FLAG_FP_SIMD_DEFERRED` / `TL_FLAG_STRUCT_DEFERRED`
(set by the loader's known-signature table). v1 behaviour and the
extension points are fixed now so the gate doesn't need redesign:

- **FP/SIMD args/returns (`v0–v7`/`d0`/`q0`): not marshaled.** The
  gate zeroes host `v0–v7` before the call (deterministic garbage
  beats inherited interpreter values), and guest `v0` is not updated
  from host `d0`. A guest calling `sin`/`atan2` gets plausible-but-
  wrong results in v1 — this is the documented top limitation.
  Extension: gate saves/restores `q0–q7` (128 bytes, mirroring
  dyld's stub binder layout) around an `{guest,host}` copy, returns
  host `d0→guest v0` / `q0→guest q0` under signature control.
- **Structs by value:** no layout conversion (register-pair vs
  stack classification, Darwin odd-register 16-byte alignment,
  packed stack args, large-struct return via `x8` beyond the
  pass-through in §6.1). Blind forwarding happens to be correct for
  Darwin→Darwin guests, which is the v1 target; ELF guests with
  by-value structs are wrong until signatures land.
- **128-bit integers:** same class — Darwin allows an odd starting
  register where SysV requires even-pair; no conversion in v1.

Follow-up that unlocks all three: a loader-side signature table
(per-symbol arg classes + counts) feeding the same
`tl_host_call_gate` signature, which gains a layout mode instead of
blind mode. The entry fields (`n_fixed_args`, `stack_bytes`, flags)
are already the seam.

## 8. Thread safety and reentrancy

- **Immutable after publication.** Stub pages are RX and never
  written after `mprotect`; entry metadata is frozen after load.
  The only mutating fields are `host_fn`/`state`, published
  atomically (release) by the resolver and read atomically
  (acquire) by dispatchers.
- **Resolution lock is short and never spans a call.** `table->lock`
  serialises `dlsym`/`dlopen` only. It is released before
  `tl_host_call_gate`, so (a) concurrent guest threads calling the
  same symbol contend once, then run lock-free; (b) a host callee
  that re-enters the interpreter (callback into guest code on the
  same thread) cannot self-deadlock; (c) a host callee that
  `longjmp`s/`exit`s through the gate holds no lock.
- **No shared scratch.** Marshaling uses the interpreter thread's
  own stack plus its own `TlCpu` (one per guest thread, owned by
  the interpreter core). The gate keeps no globals/statics; two
  threads dispatching simultaneously touch disjoint memory except
  read-mostly table state. `dlsym` itself is thread-safe.
- **Reentrancy is structural, callbacks are future work.** The gate
  can nest (host fn → guest callback → dispatch → gate …) without
  corrupting outer frames. What v1 does *not* provide is a way to
  hand a host callee a guest function pointer (e.g. `qsort`
  comparator): that needs reverse trampolines minting guest stubs
  for host→guest calls, a separate design. Documented gap, same
  family as §7.
- **Fork:** a forked child inherits resolved pointers and RX pages
  (`MAP_PRIVATE`); resolvers that were mid-`dlsym` at fork are the
  caller's problem in the usual `pthread_atfork` sense — v1 assumes
  no guest thread is inside resolution across a guest `fork` call
  (the guest `fork` goes through this very trampoline, §6, from a
  single dispatching thread).

## 9. Failure-mode summary

| Situation | Result |
|---|---|
| PC in stub range, slot-aligned | dispatch (§6) |
| PC in stub range, mid-slot | fatal: invalid stub PC |
| Symbol resolves | native call; `x0 := rax`; `pc := x30` |
| Symbol missing, strong | fatal diagnostic, exit 1; no call |
| Symbol missing, weak | `x0 := 0`; `pc := x30`; continue |
| SysV variadic, unknown `n_fixed` | fatal diagnostic, exit 1 (`TL_DISPATCH_UNSUPPORTED`) |
| FP/SIMD or struct arg (known) | called blind/deferred (§7); deterministic `v0–v7 = 0` |
| Table full at load / > 65 535 imports | `add()`/`create()` fail → loader load error (exit 126) |
| Guest writes to stub page | guest fault (RX page); not translator-recoverable in v1 |

## 10. API surface (`TranslationLayer/src/trampoline.h`)

| Function | Caller | Notes |
|---|---|---|
| `tl_trampoline_table_create(n)` | loader | mmap RX pages, fill slots |
| `tl_trampoline_add(...)` | loader | returns guest address to bind |
| `tl_trampoline_set_guest_errno(...)` | loader | optional (§6.3) |
| `tl_trampoline_lookup_pc(...)` | interpreter | per-step range check (§4) |
| `tl_trampoline_dispatch(...)` | interpreter | resolve → gate → `x0`, `pc=x30` |
| `tl_trampoline_resolve[_all](...)` | interpreter/loader | cached `dlsym` (§5) |
| `tl_host_call_gate(...)` | dispatch only | assembly; contract in §6 |

## 11. Explicit follow-ups (not v1)

1. `trampoline.S`: gate implementation (register/stack setup above,
   `q0–q7` save slots reserved in the frame layout from day one).
2. Loader signature table: per-symbol `n_fixed_args`, `stack_bytes`,
   FP/struct flags — turns §7 deferred entries into correct calls.
3. Reverse (host→guest) callback trampolines for `qsort` & friends.
4. Format-string-driven variadic reconstruction for the ELF printf
   family, if real ELF guests need more than the fixed table in §6.2.
