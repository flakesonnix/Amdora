# 19 — `sysctl(3)` MIB-form intercept: `CTL_HW`/`CTL_KERN` synthesis, all other MIBs forwarded

| | |
|---|---|
| Agent | 19/50 — sysctl MIB form (next) |
| Owns | What an **arm64 guest** is told by the numeric-MIB entry point `_sysctl(mib,…)` (and its companion `_sysctlnametomib`), and how tl intercepts it: which MIBs tl synthesizes with arm answers, which it suppresses, and which it forwards verbatim |
| Policy source | `agents-node/08-sysctl-features.md` (SYNTH/FORWARD/ZERO/ENOENT dispositions, §4) — this doc does **not** re-decide policy; it specifies the MIB-form implementation of it. Byname policy lives in 08 §4–5 and is referenced, not repeated |
| Related | `agents-app/06-dyld-stubs.md` §4.4 (`_sysctl` row), `agents-node/16-simd-cpu-detect.md` §4.1 (`hw.optional.arm.FEAT_*` aliases, `hw.cpufamily→0`), `agents-node/18-node-syscalls.md` §5.2 |
| Host facts below | Verified live on the dev host (Intel i7-9750H, macOS 15.8.5/Darwin 24.6.0, x86_64) via `sysctl`/`sysctlnametomib`/`sysctl()` probes. Dynamic MIB numbers are **examples from this host, never hardcoded** (§3) |

**Decision in one paragraph:** add a `"sysctl"` case beside the existing
`"sysctlbyname"` case in `host_call_dispatch` (`src/tl.c:871`) and a
companion `"sysctlnametomib"` case. `tl_sysctl_mib()` bounded-reads the
guest MIB, applies 08's dispositions keyed by exact MIB match — synthesize
arm identity/capability answers for the `CTL_HW` leaves in §4.1, suppress
the two x86-only subtrees (§4.5), forward everything else to a cached host
`sysctl` pointer verbatim — and refuses all writes with `EPERM`. Dynamic
(`OID_AUTO`) MIB ids are learned from the host at tl startup via host
`sysctlnametomib`, never baked in as constants; names that do not exist on
the x86 host at all get tl-private MIBs (§5) so byname and MIB forms stay
coherent. No `CTL_KERN` leaf is synthesized: KERN coherence is achieved by
forwarding (§4.2) plus suppressing `kern.crypto.*`.

---

## 1. Current state and the leak

`src/tl.c:871-891` intercepts only `sysctlbyname`, with ad-hoc checks
(`hw.machine`/`hw.optional.arm64`/`hw.cputype`/…). `_sysctl` has **no**
case, so it falls through to the generic host trampoline (`tl.c:1054`
`tl_host_call(fn,…)`), passing the guest MIB pointer straight to the x86
host kernel. Verified consequences on the dev host:

| Guest MIB query | Host answer today (leak) | Native arm64 expectation |
|---|---|---|
| `sysctl({6,1})` `HW_MACHINE` | `"x86_64"` | `"arm64"` |
| `sysctl({6,108}*)` `hw.cputype` | `7` (`CPU_TYPE_X86_64`) | `0x0100000C` (`CPU_TYPE_ARM64`) |
| `sysctl({6,109}*)` `hw.cpusubtype` | `8` | masked guest subtype (`0` = `ARM64_ALL` typical) |
| `sysctl({6,111}*)` `hw.cpufamily` | `260141638` (Intel family) | unknown/`0` (08 §4.1 note, 16 §4.1) |
| `sysctl({7,107,112}*)` `machdep.cpu.brand_string` | `"Intel(R) Core(TM) i7-9750H…"` | `ENOENT` (absent on Apple Silicon) |
| `sysctl({1,289,101}*)` `kern.crypto.sha256` | `"SHA256_VNG_INTEL_AVX2"` | `ENOENT` until claimed (08 §4.4) |

`*` = host-assigned dynamic id on this host (§3); a guest that hardcodes
header constants hits the fixed rows (`{6,1}`), a guest that learned its
MIB via `sysctlnametomib` hits the dynamic rows — **both paths leak
today**, which is why the intercept must cover fixed *and* learned ids.

Two defects in the existing byname case this change must not copy:
(a) its `hw.machine_arch`/`hw.cpu64bit_capable` discrimination heuristic
(`nm[15]=='6'`) is fragile — use exact `strcmp` table matches only;
(b) it ignores the write direction (`newp`): synthesized answers silently
succeed on writes, and unlisted names fall through so the host may
actually perform the write. The MIB handler refuses writes first (§6).

## 2. Entry points and argument layout

```c
int sysctl(int *mib, unsigned miblen, void *oldp, size_t *oldlenp,
           const void *newp, size_t newlen);              /* x0..x5 */
int sysctlnametomib(const char *name, int *mib, size_t *sizep); /* x0..x2 */
```

In `host_call_dispatch` these arrive as `cpu.x[0..5]` (both functions are
non-variadic, ≤6 args, so no stack-arg marshal is needed — same as the
existing byname case). `mib` components are 32-bit `int`s in guest memory;
`miblen` is a count of components (`u_int`, zero-extended in `x1`);
`oldlenp`/`sizep` are `size_t*` (8 B on both arches). Guest and host
buffers are identity-mapped in-process, so forwarded calls pass guest
pointers unchanged (08 §5, 18 §5.1).

## 3. MIB anatomy — fixed ids vs. learned dynamic ids

Top level (`sys/sysctl.h`, verified): `CTL_KERN=1`, `CTL_VM=2`,
`CTL_VFS=3`, `CTL_NET=4`, `CTL_DEBUG=5`, `CTL_HW=6`, `CTL_MACHDEP=7`,
`CTL_USER=8`, `CTL_MAXNAME=12` components. Two kinds of leaves live under
`CTL_HW`/`CTL_KERN`, and the distinction drives the whole design:

1. **Fixed header ids** (`HW_*` 1–27 in `CTL_HW_NAMES`, `KERN_*` 1–71),
   identical on every Darwin host/arch. Guests hardcode these from the
   header (`int mib[2] = {CTL_HW, HW_MACHINE}`). Match these by constant.
2. **Dynamic ids** (`OID_AUTO`, assigned at boot, ≥100 in practice):
   `hw.cputype`, `hw.cpusubtype`, `hw.cpu64bit_capable`, `hw.cpufamily`,
   `hw.pagesize`'s byname form, most `hw.optional.*` and
   `machdep.cpu.*`/`kern.crypto.*` leaves. These have **no header
   constant**, differ per arch/kernel, and are reachable in MIB form only
   by learning them via `sysctlnametomib` (or hardcoding a number observed
   on some other machine — non-portable even natively).

Verified on this x86 host (learn at runtime; do not hardcode):

| Name | MIB on this host | Components |
|---|---|---|
| `hw.cputype` / `cpusubtype` / `cpu64bit_capable` / `cpufamily` | `{6,108}` / `{6,109}` / `{6,110}` / `{6,111}` | 2 |
| `hw.optional` (node) / `hw.optional.floatingpoint` / `…sse` / `…sse2` / `…sse4_1` / `…x86_64` / `…avx2_0` | `{6,103}` / `{6,103,101}` / `{6,103,103}` / `{6,103,104}` / `{6,103,107}` / `{6,103,109}` / `{6,103,116}` | 2 (node), 3 (leaves) |
| `machdep.cpu` (node) / `machdep.cpu.brand_string` / `…features` | `{7,107}` / `{7,107,112}` / `{7,107,124}` | 2, 3 |
| `kern.crypto` (node) / `kern.crypto.sha256` | `{1,289}` / `{1,289,101}` | 2, 3 |
| `kern.osproductversion` | `{1,134}` | 2 |
| `hw.perflevel0.logicalcpu` | `{6,100,102}` | 3 |
| `hw.pagesize` (byname) vs `HW_PAGESIZE` | `{6,115}` **8-byte** vs `{6,7}` **4-byte int** | 2 — same name, different type/size per form |

Also verified: some names exist in one universe only — on this host
`sysctlnametomib("hw.optional.neon")`, `("hw.optional.arm64")`,
`("hw.machinearch")` and `("hw.machine_arch")` all fail `ENOENT`, and
`sysctl({6,12})` (`HW_MACHINE_ARCH`) and `sysctl({6,11})`
(`HW_FLOATINGPT`) return `ENOENT`. A byname-only table therefore cannot
be mechanically translated to MIBs: arm-only names need tl-private MIBs
(§5) and header-fixed-but-host-absent ids need synthesis without learning
(§4.1). Optionally-shaped subtrees are **3-component** (`{6,103,X}`) —
the matcher must handle variable length, not just pairs.

## 4. Dispositions by MIB

Disposition names are 08 §4's: **SYNTH** (tl writes the typed value),
**FORWARD** (host kernel answers, value/size/errno verbatim), **ZERO**
(success, typed `0`), **SUPPRESS** (`-1`/`ENOENT`, as absent natively).
All synthesized rows share one canonical entry with the byname table
(08 §5 step 3): `{name, kind, value}` plus MIB columns added by this doc,
so byname and MIB can never diverge for the same OID.

### 4.1 `CTL_HW=6` — synthesized arm answers

Fixed header ids (match by constant, exact length 2):

| MIB | Name | Answer | Why |
|---|---|---|---|
| `{6,1}` `HW_MACHINE` | `hw.machine` | string `"arm64"` (size 6 incl. NUL) | slice/dispatch selection (08 §4.1) |
| `{6,12}` `HW_MACHINE_ARCH` | `hw.machine_arch` | string `"arm64"` | MIB twin of the above; **synthesize even though host returns `ENOENT`** |
| `{6,4}` `HW_BYTEORDER` | `hw.byteorder` | int32 `1234` | same both arches; listed so the table is complete |
| `{6,13}` `HW_VECTORUNIT` | — (legacy NEON gate) | int32: `1` baseline / `0` conservative | MIB twin of `hw.optional.neon`'s dial (08 §4.2); host also answers `1`, so dial coherence requires synthesis |
| `{6,11}` `HW_FLOATINGPT` | — (deprecated) | int32 `1` | host `ENOENT`; FP is present. *Optional row* — see §10 |

Dynamic ids (learned at startup, §7; exact length 2):

| Name | Answer |
|---|---|
| `hw.cputype` | int32 `0x0100000C` (`CPU_TYPE_ARM64`) |
| `hw.cpusubtype` | int32 selected guest subtype, masked (`0` typical; never x86 `8`, never PACCAP in strip mode — 08 §4.1) |
| `hw.cpu64bit_capable` | int32 `1` |
| `hw.cpufamily` | int32 `0` (unknown; an Intel family must not leak — 16 §4.1) |

Three-component `hw.optional.*` leaves (`{6,103,X}` learned, or private
`{6,20000,X}` per §5; exact length 3): `hw.optional.arm64`→`1`,
`hw.optional.floatingpoint`→`1`, `hw.optional.neon` (+ aliases
`AdvSIMD`/`arm.AdvSIMD`, 16 §4.1)→dial (`1` baseline/`0` conservative),
crypto/`FEAT_*` rows→dial per 08 §4.2 / 16 §4.1 (claimed `1` **iff** tl
implements the guest instructions, else `0` success — never forward a
host `ENOENT` for a name the byname form answers, and never forward a
host `1`). x86 `hw.optional.*` leaves learned on the host
(`sse`, `sse2`, `sse3`, `supplementalsse3`, `sse4_1/4_2`, `x86_64`,
`avx*`, `fma`, `bmi1/2`, `mmx`, `aes`, `f16c`, `rdrand`, … per 08 §4.4)
→ **ZERO** int32 `0`. The bare node `{6,103}` (length 2) is **not**
synthesized: forward it (host `ENOENT`, verified — a node has no value).

### 4.2 `CTL_KERN=1` — forwarded, plus one suppression (no synthesized leaf)

08 §4.3 forwards every fixed KERN leaf; MIB form inherits that. Forward
verbatim (host-truthful; the kernel serving guest trampolines *is* this
kernel): `KERN_OSTYPE{1,1}` string, `KERN_OSRELEASE{1,2}` string,
`KERN_OSREV{1,3}` int, `KERN_VERSION{1,4}` string (the
`RELEASE_X86_64` suffix is an accepted honest leak, 08 §4.3/§7),
`KERN_HOSTNAME{1,10}` string, `KERN_BOOTTIME{1,21}` `timeval` (16 B),
`KERN_OSVERSION{1,65}` string, and the learned dynamic
`kern.osproductversion` (`{1,134}` here) string. All other `KERN_*`
(incl. 3-component subtrees like `KERN_PROC`, `KERN_IPC`) forward.
**Exception:** the `kern.crypto` subtree `{1,289,…}` (learned prefix,
§4.5) is SUPPRESS — never forward an `INTEL_*` vendor string to arm64
guest code (08 §3.1/§4.4). There is deliberately no synthesized KERN
answer: rewriting `kern.version`/`osrelease` would gate the guest onto a
kernel that is not serving it (08 §3.2).

### 4.3 `CTL_HW=6` — forwarded leaves

Everything not in §4.1 forwards (host RAM/CPU/cache truth, 08 §4.3):
fixed `{6,2}` `HW_MODEL`, `{6,3}` `HW_NCPU`, `{6,5}` `HW_PHYSMEM`
(int32 — distinct from the quad below), `{6,6}` `HW_USERMEM`,
`{6,7}` `HW_PAGESIZE` (int32 form; forward **both** this and the learned
8-byte `{6,115}` byname twin — §3.4 of 08: pagesize stays host-true until
the VM layer emulates 16K pages, then all sources change together),
`{6,8}` `HW_DISKNAMES`, `{6,9}` `HW_DISKSTATS`, `{6,10}` `HW_EPOCH`,
`{6,16..23}` cache lines/sizes + `HW_TB_FREQ`, `{6,24}` `HW_MEMSIZE`
(uint64 quad), `{6,25}` `HW_AVAILCPU`, `{6,26}` `HW_TARGET`,
`{6,27}` `HW_PRODUCT`; learned dynamics incl. `hw.activecpu`,
`hw.physicalcpu[_max]`, `hw.logicalcpu[_max]`, `hw.cputhreadtype`,
`hw.cpufrequency*`/`busfrequency*`/`tbfrequency`, cache sizes,
`hw.nperflevels`, `hw.perflevelN.*` (3-component, forwarded as-is),
`hw.packages`. Absence is also forwarded faithfully (e.g. a missing
cache size → host `ENOENT`).

### 4.4 Other top-level MIBs — forwarded

`CTL_VM=2`, `CTL_VFS=3`, `CTL_NET=4`, `CTL_DEBUG=5`, `CTL_USER=8`
(e.g. `{8,1}` `USER_CS_PATH`): forward verbatim, values, sizes and errno
alike, including host `ENOENT`/`EINVAL` for unknown/invalid ids.
`CTL_MACHDEP=7` forwards **except** the `machdep.cpu` prefix (§4.5);
other machdep subtrees keep host answers (open question, §10).
`CTL_UNSPEC=0` and ids `>8`: forward (host decides; verified `{0,0}` →
`ENOENT`, `{9,1}` → `ENOENT`). Forwarding is per-call with **no caching**
(unlike 08's byname cache suggestion): MIB leaves include mutable and
variable-length structs (`KERN_BOOTTIME`, `KERN_PROC`, `vm.*`, `net.*`)
whose host semantics — including size-growth on retry — must pass
through untouched.

### 4.5 Suppressed prefixes (learned, length ≥ prefix)

| Prefix (learned on this host) | Covers | Disposition |
|---|---|---|
| `{7,107}` = `machdep.cpu` | `brand_string`, `features`, `leaf7_features`, `extfeatures`, … | SUPPRESS `ENOENT` (08 §4.4; do not fabricate an `"Apple M…"` brand) |
| `{1,289}` = `kern.crypto` | `sha256`, `aes.ecb.encrypt`, … | SUPPRESS `ENOENT` until/unless the matching §4.1 crypto bit is claimed, then an `*_ARM_*` string may be synthesized (08 §4.4) |

Prefix match is on the first 2 components with `miblen ≥ 3` for leaves
(the bare 2-component node query forwards, matching host `ENOENT`).
Never forward these subtrees.

## 5. `sysctlnametomib` companion — required for a coherent MIB universe

A guest's normal MIB workflow is `sysctlnametomib(name)→mib` then
`sysctl(mib)`. If tl intercepts only the second call, names absent on the
x86 host (`hw.optional.neon`, `hw.machine_arch`, every `FEAT_*`) fail at
step 1 with a forwarded `ENOENT` while their byname twins succeed — an
incoherent dual-path world (§3.3 of 08). So `"sysctlnametomib"` gets its
own dispatch case, resolved **before** the generic trampoline:

| Name class | Answer |
|---|---|
| Fixed SYNTH (`hw.machine`→`{6,1}`, `hw.machine_arch` **and** `hw.machinearch`→`{6,12}`, `hw.byteorder`→`{6,4}`) | canonical fixed MIB |
| Dynamic SYNTH with a learned host MIB (`hw.cputype`, …) | the learned MIB |
| SYNTH names absent on host (`hw.optional.arm64`, `…neon`+aliases, `hw.optional.armv8_*`, `hw.optional.arm.FEAT_*`, …) | **tl-private MIB**: `{6, 20000, index}` — a reserved 3-component space under `CTL_HW` (20000 ≫ any observed host-assigned id, max `289` here; indices assigned in synth-table order, aliases share an index). Private MIBs are matched before forwarding and are **never forwarded** (a stray forward would harmlessly `ENOENT` on the host) |
| ZERO names that exist on host (x86 `hw.optional.*`) | learned MIB (so `sysctl` returns typed `0`, preserving the ZERO-vs-ENOENT distinction across both forms) |
| SUPPRESS names (`machdep.cpu.*`, `kern.crypto.*`) | `-1`/`ENOENT` here (absent natively); a guest that hardcoded the MIB anyway still hits §4.5 in `sysctl` |
| Everything else | forward host `sysctlnametomib` verbatim |

Protocol for the synthesized rows: on entry `*sizep` is the caller's
capacity **in components**. Success → write MIB, `*sizep` = component
count, return `0`, guest errno preserved. `mib == NULL` with valid
`sizep` → size query: `*sizep` = needed count, return `0` (verified host
behavior). Too-small buffer → `-1`, guest errno `ENOMEM`, mib buffer
untouched, `*sizep` = needed count (documented deviation: this host sets
`*sizep=0` on short-buffer failure — verified; `needed` is the usable
answer and mirrors `sysctl`'s `ENOMEM`+needed convention). `name==NULL`
or `sizep==NULL` → `-1`/`EFAULT` without dereferencing (never forward
NULLs: host `sysctl` segfaults on NULL `oldlenp`/`mib`, §6).

## 6. Protocol, validation, errno

Order of checks in `tl_sysctl_mib` (first failure wins; deliberate, since
several invalid inputs crash the host kernel path and must never reach it):

1. **Bounded MIB read.** `mib==NULL` → `-1`/`EFAULT`. `miblen==0` or
   `miblen>CTL_MAXNAME(12)` → `-1`/`EINVAL` (verified host answers for
   both, `*oldlenp` unchanged). Otherwise read `min(miblen,12)` int32s
   with `rd_mem` (4 B each, sign-extended; guests pass stack arrays —
   `rd_mem`'s existing fault recovery applies). Never read more than
   `miblen` components.
2. **Write refusal.** `newp!=NULL` → `-1`/`EPERM`, for synthesized,
   suppressed, forwarded and unknown MIBs alike (08 §4.4: tl never
   forwards a kernel write; a guest `sysctl({1,10},…,"x",…)` must not
   rename the host).
3. **`oldlenp` check.** `NULL` → `-1`/`EFAULT` (host segfaults; verified).
4. **Exact/prefix match** (§4): synthesized rows require exact length
   (2 or 3); suppression prefixes require `miblen≥3` (§4.5). No match →
   forward (§7).
5. **Size protocol, uniformly for SYNTH/ZERO** (08 §1):
   `oldp==NULL` → `0`, `*oldlenp` = exact needed size (strings include
   NUL: `"arm64"`→6; int32→4). Short buffer (`*oldlenp<needed`) → `-1`,
   guest errno `ENOMEM`, `*oldlenp=needed`, buffer untouched (no partial
   writes). Exact fit → copy the typed value (direct `memcpy` for
   strings/identity-mapped buffers, as the existing byname case does;
   `wr_mem` for scalars if preferred — never `wr_mem` chains for strings
   longer than 8 B), `*oldlenp=needed`, return `0`.
   SUPPRESS → `-1`/`ENOENT` on every form including size query,
   `*oldlenp` unchanged.
6. **Returns/errno.** `x0 = 0` or `(uint64_t)-1`, `pc = strip_pac(x30)`
   (existing convention). Failure → host/synthetic errno copied into the
   **guest** errno cell via the single setter (agents-app/06 §5; until
   that cell lands, mirror the existing byname case's `errno=` placeholder
   — one place to fix later, not per-case). Success → guest errno
   preserved.

## 7. Implementation shape in tl

One case added beside `sysctlbyname` in `host_call_dispatch`, entered
before the generic fallthrough (dispatch is name-keyed, so imports and
guest `dlsym("sysctl")`/`dlsym("sysctlnametomib")` resolutions — which
reach dispatch by host-function address — are both covered; host-library
internal calls are untouched and correctly see host answers):

```c
if(!strcmp(name,"sysctlbyname")){ /* existing case, extended per 08 §5 */ }
if(!strcmp(name,"sysctl"))          { tl_sysctl_mib(cpu.x[0..5]); return; }
if(!strcmp(name,"sysctlnametomib")) { tl_nametomib(cpu.x[0..2]); return; }
```

`tl_sysctl_mib` logic (static tables; no per-call allocation; safe on any
guest thread after one-time init):

1. **Startup learning** (`pthread_once` at load, before guest threads;
   also resolve `host_sysctl`/`host_nametomib` fn pointers from
   libSystem here): for each dynamic SYNTH/ZERO name and each §4.5 prefix
   name, call host `sysctlnametomib` once and store the returned MIB in
   the row. Failure modes: dynamic-but-expected name missing → assign a
   private MIB (§5) and continue (byname/MIB coherence beats host
   fidelity); optional x86 name missing → drop its ZERO row (nothing to
   zero — host `ENOENT` is already the answer). Apply the
   `TL_SYSCTL_FEATURES` dial (08 §4.2) to neon/vectorunit/crypto values
   **here**, once — no env parsing per call.
2. **Validate + decode** per §6 steps 1–3.
3. **Match** against the unified synth table (fixed rows, learned rows,
   private rows — private first, then fixed/learned, then §4.5 prefixes)
   and apply §6 step 5 for SYNTH/ZERO/SUPPRESS.
4. **Forward** otherwise: direct call of the cached host `sysctl` with
   the original guest pointers/lengths (6 fixed args; no varargs/stack
   marshal). Capture `errno` immediately; `-1` → copy host errno to the
   guest cell, `0` → preserve guest errno. Unknown MIBs therefore return
   genuine host `ENOENT`/`EINVAL` — no fake success anywhere (08 §3.1).
5. **Trace:** under `TL_TRACE_IMPORTS`, one line per distinct MIB at
   first query — `sysctl {6,1} -> SYNTH "arm64"`, `-> FORWARD`,
   `-> SUPPRESS ENOENT`, `sysctlnametomib hw.cputype -> {6,108}` — via a
   bounded seen-set, so probe storms don't spam.

The raw-`svc` bypass (nostdlib guest, syscall 202 — 08 §5) must route to
this same handler when the svc path exists; the handler takes raw
registers/pointers precisely so it can be shared. Out of scope here:
`sysctlbyname` table contents (08 §4), guest errno cell
(agents-app/06), pagesize policy (agents/05).

## 8. Byname ↔ MIB parity invariant

For every name in both forms, answers must agree (type, size, value,
success/`ENOENT`):

| Name | byname (08 §4) | MIB (§4 here) |
|---|---|---|
| `hw.machine` | `"arm64"` | `{6,1}` `"arm64"` |
| `hw.cputype`/`cpusubtype`/`cpu64bit_capable` | synth | learned `{6,108/109/110}` synth |
| `hw.optional.neon`/`arm64`/`floatingpoint` | synth `1` (dial) | learned/private 3-comp, same dial |
| `hw.optional.x86_64` etc. | ZERO `0` | learned 3-comp ZERO `0` |
| `machdep.cpu.*` | `ENOENT` | `nametomib` `ENOENT`; prefix SUPPRESS |
| `kern.crypto.*` | `ENOENT` | `nametomib` `ENOENT`; prefix SUPPRESS |
| `hw.memsize`, `kern.osrelease`, … | FORWARD | FORWARD, same host bytes |

Names with **no** MIB twin stay triple-checked by this invariant:
`hw.optional.*` on a host where the node doesn't exist at all is
answered only via the private/{6,103} rows above — the fixture (§9)
asserts the private round-trip explicitly.

## 9. Verification

Arm64 guest fixture linked against libSystem, printing
`form oid rc size value errno` per query; preset guest errno to 42 before
each call and assert it survives successes. Compare forwarded rows
byte-for-byte against host `sysctl -n` / a direct host-side `sysctl()`
reference run.

1. **Fixed SYNTH:** `{6,1}`→`"arm64"` size 6; `{6,12}`→`"arm64"` (host
   alone says `ENOENT`); `{6,4}`→`1234`; `{6,13}`→dial.
2. **Dynamic SYNTH:** `sysctlnametomib("hw.cputype")`→MIB→`sysctl`→
   `0x0100000C`; subtype masked (never `8`); `cpu64bit_capable`→`1`;
   `cpufamily`→`0`.
3. **Private round-trip:** `sysctlnametomib("hw.optional.neon")` succeeds
   with a `{6,20000,X}` MIB; `sysctl` on it → dial value; byname twin
   agrees (§8 table asserted row by row).
4. **ZERO/suppress:** learned `hw.optional.x86_64` MIB → success `0`
   size 4; `{7,107,112}` → `-1`/`ENOENT`; `{1,289,101}` → `-1`/`ENOENT`;
   `sysctlnametomib("machdep.cpu.features")` → `-1`/`ENOENT`.
5. **Forwarded equality:** `{6,24}` memsize, `{6,3}` ncpu, `{1,2}`
   osrelease, `{1,65}` osversion, `{1,21}` boottime (16 B, sane
   `tv_sec`), `{8,1}` cs_path — all byte-identical to host; `{6,7}`
   (4 B) and learned pagesize MIB (8 B) both return host `4096` in their
   own sizes.
6. **Protocol edges:** size query (`oldp=NULL`) exact for SYNTH/ZERO;
   2-byte buffer for `{6,1}` → `-1`/`ENOMEM`, `*oldlenp==6`, then succeeds
   on retry; `miblen==0` and `13` → `-1`/`EINVAL`; single `{6}` →
   host `EINVAL` via forward; `{6,999}` → host `ENOENT`; `mib==NULL`
   and `oldlenp==NULL` → `-1`/`EFAULT` (process survives);
   `sysctlnametomib` short buffer → `-1`/`ENOMEM` + needed count,
   NULL out-buffer → size query `0`.
7. **Writes:** `sysctl({6,1},…,newp)` and `sysctl({1,10},…,"pwned",…)`
   → `-1`/`EPERM`; host values unchanged afterwards.
8. **No fake success:** fixture under `TL_TRACE_IMPORTS=1` shows zero
   `unresolved import … -> stub returning 0` for `sysctl`/
   `sysctlnametomib`, and first-query lines match §7's format.

## 10. Open questions

- `{6,11}` `HW_FLOATINGPT` synthesis (§4.1) is a judgment call: the
  selector is deprecated/absent here and possibly natively too.
  Synthesizing `1` is safe (FP *is* present; probes test non-zero) but
  deviates from a strict native-absence answer. Drop the row if a guest
  is found that branches on its absence.
- `HW_VECTORUNIT{6,13}` dial-tying (§4.1) is this doc's extension of
  08's neon dial to the legacy MIB gate; confirm against a guest that
  probes `{6,13}` before relying on `conservative→0`.
- Guests that hardcode dynamic MIB numbers observed on a *different*
  arm64 Mac (e.g. that machine's `hw.cputype` id) cannot be honored:
  such numbers are non-portable even Mac-to-Mac. Learned-at-startup (§7)
  is the correct universe; document, don't chase.
- Non-`cpu` `CTL_MACHDEP` subtrees forward today (§4.4). If a guest
  probes x86 power-management machdep leaves (`machdep.xcpm.*`), apply
  the §4.5 pattern (learn prefix, suppress) — evidence first.
- `TL_SYSCTL_FEATURES=host` (08 §4.2 debug dial) in MIB form means:
  skip synthesis *and* private rows, forward fixed+learned verbatim —
  used only to reproduce raw-forwarding bugs.
