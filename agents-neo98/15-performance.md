# 15 — Performance: measured tl interpreter MIPS, Neo98 double-JIT model, startup-time estimate

| | |
|---|---|
| Agent | 15/20 — performance measurement |
| Question | How fast is `tl`'s pure AArch64 interpreter today, what does running Neo98 (own C++ + FEX/Unicorn-TCG-generated AArch64) on top of it cost, and how long until a first window/desktop? |
| Method | Tight guest loops compiled for arm64 Mach-O, run under the shipped `tl-run`, capped with `TL_MAX_STEPS`, wall-timed. All numbers below are measured on this host unless explicitly labelled *guess/model*. |
| Scratch | `/tmp/neo98-a15/` (sources, binaries, `measure*.py`, `measure*.log`, `results*.json` kept there) |

**Bottom line:** the interpreter does **27–41 MIPS** on few-region tight loops,
**~5 MIPS** once the guest has ~2000 registered regions, and **~2 MIPS** on a
NEON load/store loop. Neo98-under-tl is the many-regions, memory-and-host-call
heavy case, so plan on an **effective 2–10 MIPS**, i.e. **0.3–2M x86 guest
instructions/s end-to-end** once FEX/Unicorn expansion is included — the same
band agents 04 (§3.8) derived independently. First host window (setup
assistant): **tens of seconds to a few minutes** (guess, §4). First Win98
desktop on a prepared drive: **~10 min–several hours, central estimate
~30 min**. First-logon-with-RunOnce: hours — do not attempt (§4.3).

---

## 1. Measurement setup (reproduce it)

Host: Intel i7-9750H Mac (`Darwin 24.6.0 x86_64`), `tl`/`tl-run` is the
shipped x86_64 build (`-O2`, newer than `src/`). Invocation matters:
`tl-run` selects run mode from `argv[0]`, so there is **no `run` subcommand**
(`src/main.c:185-209`):

```sh
TL="/Users/lucy/Documents/Default Project/TranslationLayer/tl-run"
clang -target arm64-apple-darwin -nostdlib -static -Wl,-e,__start -O2 -o loop_alu.arm64 loop_alu.S
/usr/bin/time -p env TL_MAX_STEPS=1000000 "$TL" loop_alu.arm64
# tl-run: TL_MAX_STEPS exceeded at pc=0x10430a2fc   (exit 124)
# real 0.03 / user 0.03
```

There is **no `loop.c` in `tests-src/`** (only args/fib/float/hello/malloc/
neon/thread) — the 200M-step calibration guest in agents-next/31 §6.5, 32 §6.6
and 33 §2.2 is still a plan, so these scratch loops are its stand-in. Two
method warnings found the hard way:

* A naive C loop (`sum += i*3+1`) is **closed-form folded by clang -O2 into
  no loop at all** (verified with `otool -tv`: only the exit syscall remains).
  The C loops here use a `sum*31+i` recurrence; the asm loops are exact.
* `TL_MAX_STEPS` is a **per-`run_interp()` local counter** (`src/interp.c:70,102`),
  reset at every initializer and every recursive guest-callback entry — the
  cumulative counter agents-next/33 §2.1 requires (M2.5) has **not** landed in
  this build. Counts below are therefore per-segment; the pure loops make no
  host calls, so for them steps == instructions executed, exactly.

Loader/process overhead is ~7–9 ms (`TL_MAX_STEPS=1000`: 0.007–0.009 s ×5),
<1% at ≥10M steps. Scaling is linear (ALU: 1M/10M/100M/200M all ≈30 MIPS
class). This machine was shared with other agents (loadavg hit 27); the
headline table is therefore the **interleaved** run (5 rounds, round-robin so
contention hits all loops equally; per-loop spread mostly ±5%).

## 2. Measured MIPS (interleaved, `TL_MAX_STEPS=100M`, median of 5)

Loop bodies (all in `/tmp/neo98-a15/`): `loop_alu.S` ADD/SUBS/B.ne;
`loop_alu_c.c` compiler-generated shifted-add recurrence; `loop_mem.S`
unsigned-imm ldr/str; `loop_memreg.S` register-offset ldr/str; `loop_mixed.S`
12-insn FEX-like block (2×ldr, 2×str, shifted add, madd, tst, csel, subs/b.ne);
`loop_call.S` `bl`/`ret` per iteration.

| Guest loop | Median wall (100M steps) | MIPS | Min-time MIPS |
|---|---:|---:|---:|
| `loop_call.S` (bl+add+ret) | 2.460 s | **40.6** | 41.4 |
| `loop_alu.S` | 2.773 s | **36.1** | 37.0 |
| `loop_alu_c.c` (clang -O2) | 2.867 s | **34.9** | 35.2 |
| `loop_memreg.S` (reg-offset ld/st) | 3.347 s | **29.9** | 30.4 |
| `loop_mem.S` (unsigned-imm ld/st) | 3.485 s | **28.7** | 29.6 |
| `loop_mixed.S` (FEX-like block) | 3.684 s | **27.1** | 27.5 |

Cross-check at the agents-next protocol size (`TL_MAX_STEPS=200M`, 3 runs,
earlier and noisier): ALU median 6.845 s = **29.2 MIPS** — same band. So:
**few-region pure-GP interpretation ≈ 27–41 MIPS on this Intel host.**
Decode position in the big if-chain (`interp.c`: branches/ADD-imm early,
unsigned-imm ld/st at `:948`) costs only ~20% — the compiler has clearly
turned much of the chain into a decision tree, and it is not the bottleneck
at small region counts (see §3).

### 2.1 The two cliffs: region count and NEON load/store

**(a) Registered regions.** `loop_regions.c` (libSystem-linked) mmaps N
disjoint 4 MiB-spaced regions, then runs the ALU recurrence. Each guest
`mmap` registers a region (`src/hostcall.c:709` in this tree's numbering).
`TL_MAX_STEPS=100M`, 3 interleaved rounds:

```
round0 regions=n0    wall=2.917s  mips=34.28     regions=n2000 wall=19.973s mips=5.01
round1 regions=n0    wall=5.338s  mips=18.73     regions=n2000 wall=20.783s mips=4.81
round2 regions=n0    wall=5.278s  mips=18.95     regions=n2000 wall=23.783s mips=4.20
n2000: median 20.783s 4.81 MIPS
```

Within-round slowdown **4–7×** for ~2000 regions (~5 → 4.8 MIPS). Why so much
for a binary search? `in_regions` (`src/memory.c:125-145`) is called **twice
per fetched instruction** (loop head `interp.c:75`, then again inside
`rd_mem` at `:104`), plus once per data access and once per `strip_pac` on
every `BR/BLR/RET`. Binary-search probes are dependent, scattered loads over
a 32 KB table — at 2000 entries that's ~11 serialized probe latencies ×2
searches per instruction. This is exactly agents-next/31's target (last-region
cache); §5 ranks it first.

**(b) NEON ld/st.** `loop_simd.S` (`ldr q0,[x20]` / `add v0.2d` / `str q0,[x20]`
per iteration) takes the SIMD unsigned-imm path at `src/interp.c:797,801`,
which still does a **per-access `sigsetjmp(…,1)`** (signal-mask save per
access; first run showed 0.18 s sys per 1M steps):

```
loop_simd steps=20000000  median 9.215s  2.17 MIPS   (3 runs: 9.98/9.19/9.22 s)
loop_simd steps=200000000 1 run: 113.413s 1.76 MIPS
```

i.e. **~2 MIPS — 13× slower than the GP memory loop.** agents-next/32 §3.3
specifies removing exactly this (region-gated bare memcpy); it has not landed
for SIMD (or STXR `interp.c:863`, or `guest_stack_slot` at `hostcall.c:156`).
This matters beyond NEON user code: interpreted libc++/libc `memcpy`/`memset`
and FEX/Unicorn generated sequences for string/memory ops are full of these.

**(c) Host-call exits (context, unstable).** `loop_hostcall2.arm64` calls
`getpid()` once per iteration via the libSystem import path: best observed
2M calls in 17.4 s (**8.7 µs/call**); under load, 500k calls took 17–27 s
(34–55 µs/call). Loadavg was 11–27 during the bad runs, so treat this as
"order 10 µs per host exit, worse under load", not a constant. The exit path
is: `in_regions` miss → `import_name_for_pc` linear scan under mutex
(`src/hostcall.c:134-141`) → `host_call_dispatch` marshaling (incl.
`guest_stack_slot` sigsetjmp gathering). Neo98's own API gates are *guest*
calls when Neo98 is the guest (cheap, interpreted `bl`), so this cost applies
to its libc/libSystem/SDL/AppKit exits — still 10⁵–10⁶ during startup (agent 01 run 2 already
resolved 2784 imports before reaching NSApp code).

## 3. Double-JIT model: what tl pays for FEX/Unicorn blocks

Confirmed in source: **there is no block/decode cache in tl at all** — no
PC→decoded-block map anywhere in `src/`; `g_store_gen` (`memory.c:165-169`,
bumped once per `wr_mem`) exists only for load-exclusive validation. Every
executed AArch64 instruction, every time, pays: loop-head `in_regions` +
`rd_mem`'s second `in_regions` + `memcpy` fetch + if-chain decode, plus
`in_regions` per data access, plus `strip_pac`'s `in_regions` per block-exit
branch. FEX's own block cache therefore saves the x86→AArch64 translation
but **tl re-decodes the same AArch64 block on every execution** — a hot x86
loop spins through tl at full per-instruction cost forever.

Cost stack per x86 guest instruction under FEX-under-tl (model, anchors measured):

| Layer | Factor | Basis |
|---|---|---|
| FEX AArch64 expansion per x86 insn | ~2–6× (Unicorn TCG: ~3–10×, plus helper calls) | *guess* from FEX/TCG codegen verbosity; agent 04 §3.8 assumes similar |
| tl interpretation per AArch64 insn | **27–41 MIPS** few regions; **~5 MIPS** at ~2000 regions; **~2 MIPS** NEON-mem-heavy | **measured, §2** |
| FEX compile bursts (interpreter runs FEXCore C++ to translate each block) | native ~10–100 µs/block → interpreted ×100–1000 | *guess*; blocks-to-desktop below |
| Host exits (libc file I/O, SDL, AppKit) | ~10 µs/exit best case | **measured range, §2.1(c)** |

Effective end-to-end: at 5 MIPS / expansion 4 → **~1.2M x86 insns/s**; at
30 MIPS / expansion 2 → 15M/s best case; NEON-mem-heavy stretches drag toward
0.3M/s. This brackets agent 04's independent estimate (0.3–2M x86 insns/s,
200–2000× slower than native) and agent 20's "~200–2000×" planning factor.
For Unicorn add: TCG translation itself is interpreted guest code
(libunicorn is a mapped guest dep, 1889 syms per agent 01), and TCG block
tails/helper calls add interpreted instructions per x86 insn — strictly
worse than FEX, as the task states.

## 4. Neo98 startup: instruction-count guess and time range

*Honest labelling: this section is a static model, not a measurement. Neo98
has not been run to a window under tl by anyone yet (agents 01/20 reached
NSApp startup in inits/main).*

### 4.1 Static sizes

* Neo98 main binary (`Neo98.app/Contents/MacOS/Neo98`, agent 01): 20.6 MB,
  `__text` 7.6 MB ≈ **1.9M AArch64 instructions static**, 114 initializers
  for main alone (100–300 incl. deps per agent 07).
* Source: `/tmp/neo98/src` + `tools` ≈ **393k lines** (.cpp/.mm/.h/.S/.inc).
* 2784 imports resolved during agent 01's run 2 (inits + early main).

### 4.2 To the first host window (setup assistant)

Path: loader (native tl code, ~ms) → 114+ guest initializers → `main()` →
config/drive check → `RunAssistant` → NSWindow via host AppKit (agent 20 M1).
Guest instructions: inits (1.9M-instruction binary; executed share maybe
0.1–3M) + libc++/ObjC-runtime guest code + SDL init if SDL stays a guest dep.
Agent 01's empirical anchor: a `TL_MAX_STEPS=20000000` (per-segment) run was
**still running at the 30 s timeout**, having reached NSApp/NSAlert creation
— i.e. >20M main-segment steps (plus all initializer segments) without a
window, at an effective rate well under the pure-loop MIPS (host exits +
real instruction mix).

**Guess: 5×10⁷–5×10⁸ guest instructions to the assistant window** → at
effective 2–10 MIPS (§2.1 mix) = **~10 s–4 min**; if host-SDL routing (agent
20 M0 Stage 1) lands and inits dominate at ~30 MIPS, ~2–17 s. Say:
**tens of seconds to a few minutes**, *if* it survives the correctness walls
(agents 01/07/20 owns those; perf is not the first blocker here).

### 4.3 To the first Win98 desktop

Anchors (native, Linux x86_64, `/tmp/neo98/docs/PERFORMANCE.md` +
`FIRST-START.md`): whole first logon = **9.8 s processor** (incl. ~30 RunOnce
INF sections, a dozen program starts, 1.44M API gates); program starts
0.06–0.12 s CPU each; desktop at rest 0.05–0.18 CPU-s/s.

Steady-state start on a prepared drive (no RunOnce — agent 20 M3's entry
condition): native CPU maybe 1–3 s (*guess*). At ~2–4 GIPS effective native
throughput that's 2–12×10⁹ native instructions (Neo98 C++ + guest x86).
Under tl: C++ part ≈1:1 AArch64, x86 part ×2–6 (FEX) ⇒
**~5×10⁹–5×10¹⁰ AArch64 guest instructions**, plus FEX compile bursts
interpreted (25k–250k blocks touched × ~5k–50k guest insns each ≈
10⁸–10¹⁰, inside the same range). At effective 2–10 MIPS:

```
central:  1×10¹⁰ insns / 5 MIPS  ≈ 2000 s  ≈ 33 min
range:    5×10⁹ / 10 MIPS        ≈ 8 min
          5×10¹⁰ / 2 MIPS        ≈ 7 h
```

**Estimate: ~10 minutes to several hours, central ~30 min** — consistent
with agent 20's planning figure ("0.5 h–hours to first desktop", 4 h M3
watchdog). First logon *with* RunOnce multiplies the instruction count
roughly 3–5× again: **hours to tens of hours — use a prepared drive.**
After startup, per-action latency stays 200–2000× native (Notepad launch
0.06–0.12 s native CPU → ~30 s–4 min), and the 60 fps compose/poll loop at
desktop rest will peg the interpreter doing nothing useful. Interactive use
is not credible at these numbers regardless of correctness.

Caveat: all MIPS above are this Intel i7-9750H x86_64 build. An Apple
Silicon tl build would likely run the interpreter itself ~1.5–3× faster per
core (*unmeasured guess*); that moves 33 min to ~10–20 min, not to usable.

## 5. tl perf fixes that matter most for Neo98 (ranked by measured effect)

1. **agents-next/31 — last-region cache for `in_regions`** (+ locked search).
   Measured 4–7× at 2000 regions (§2.1a), and Neo98/FEX will live at
   hundreds-to-thousands of regions (code buffers, guest mappings, dep
   segments). Single biggest Neo98-specific win available.
2. **agents-next/32 — direct fetch + SIMD/STXR/`guest_stack_slot` sigsetjmp
   removal.** Fetch currently validates twice per instruction
   (`interp.c:75` + `rd_mem:104`); §3.2's proven-pc memcpy halves that.
   SIMD ld/st is measured at **2 MIPS vs 29** for GP (§2.1b); FEX/TCG
   string/memory sequences and interpreted libc++ `memcpy` hit this path
   constantly. Also fixes the `guest_stack_slot` armed-flag leak.
3. **agents-next/33 Q1 — decoded block cache.** No cache exists today (§3);
   FEX blocks are exactly the repeated straight-line code a block cache
   amortizes. 33's GO criteria are effectively pre-met for the Neo98
   workload (projected first-desktop ≫ any target). Note: invalidation must
   cover NEON stores to code buffers too — today SIMD stores don't bump
   `g_store_gen` (`interp.c:801` path), GP `wr_mem` does (`memory.c:169`).
4. **Hash import lookup (agents-next/30 / M5.3).** `import_name_for_pc` is a
   mutex-held linear scan per host exit (`hostcall.c:134-141`); with
   2784+ imports and 10⁵–10⁶ exits at startup, plus ~10 µs measured exit
   cost, this is seconds-to-minutes at startup scale.
5. **Cumulative step counter (33 §2.1 / M2.5).** Not a speed fix — a
   measurement prerequisite. Per-segment reset (`interp.c:70`) makes true
   Neo98 instruction counts (bisected N to first window) unmeasurable today;
   agent 01's run-2 ambiguity is the direct cost.
6. Smaller: `strip_pac` calls `in_regions` on every `BR/BLR/RET`
   (`memory.c:181`, `interp.c:160-175`) — nearly free once (1) lands, and
   skippable when the pointer has no PAC bits. `wr_mem`'s atomic
   `g_store_gen` RMW per store is minor single-threaded.

Expected combined effect if 1+2 land (the already-specified M5 batch):
effective Neo98-class throughput from ~2–5 MIPS toward the ~25–35 MIPS
few-region band — roughly **5–10×** — before any block cache. That turns
"central ~33 min to desktop" into ~3–6 min: still not interactive, but
inside a testable watchdog. The block cache (3) is what would change the
qualitative picture.

## 6. Raw evidence index

In `/tmp/neo98-a15/`: `loop_*.S`, `loop_alu_c.c`, `loop_regions.c`,
`loop_hostcall.c`, `measure.py`/`measure.log`/`results.json` (200M set,
contention-inflated, superseded), `measure2.py`/`measure2.log`/
`results2.json` (interleaved headline table), `measure3.py`/`measure3.log`/
`results3.json` (region scaling). Machine load during runs: up to loadavg 27;
interleaved medians used throughout. Safety note: nothing in `/tmp/neo98`
was written; guest loops store only to their own data segment; the one
in-text-buffer variant that faulted on RX store (exit 138) was discarded.
