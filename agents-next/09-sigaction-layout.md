# 09 — Darwin `struct sigaction` layout, `sigset_t`, `SA_*`, and `oldact` fill semantics

| | |
|---|---|
| Agent | 09/50 — sigaction layout spec |
| Owns | The exact guest-visible bytes of `struct sigaction` / `sigset_t`, the `SA_*` / `SIG_*` constants, and what the `signal()` / `sigaction()` intercepts must write back (`oldact` / return value). **Spec only — no code in this document's diff.** |
| Inputs | macOS SDK headers (§1); live host probes of `signal()`↔`sigaction()` interplay (§5); `agents-node/13-signals.md` (§0, §3, §4 — registry + delivery design this doc supplies the layout for); `src/tl.c:1224` (tl's own host `sigaction` use) |
| Output | Implementable constants + fill algorithm for the §4.2 intercepts in `agents-node/13-signals.md`. Acceptance fixtures in §6. |

**Decision in one paragraph:** guest and host are both Darwin LP64, so the
layout is copied verbatim, never translated: `struct sigaction` is 16 B
(handler union @0, `sa_mask` @8, `sa_flags` @12) and `sigset_t` is a bare
`uint32_t`. Keep a process-wide registry `TlGuestSigAction {uint64 handler;
uint32 mask; int32 flags}` per signum (default `{0,0,0}`), store what the
guest installs **verbatim**, and apply Darwin's query-time masking only when
writing `oldact` back (§4). `signal()` is sugar that installs
`{handler, mask=0, flags=SA_RESTART}` and returns the previous handler raw.
Delivery (never installing a guest VA on the host) is owned by
`agents-node/13-signals.md` §4 and is not re-decided here.

---

## 1. Verification provenance

All constants below were read from the installed SDK and re-probed at runtime,
not copied from man pages or other docs:

- SDK: `/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk`
  (`xcrun --show-sdk-path`), host macOS 15.8.5 (24H350), Apple clang 17.0.0.
- Headers: `usr/include/sys/signal.h`, `usr/include/signal.h`,
  `usr/include/sys/_types.h`, `usr/include/sys/_types/_sigset_t.h`
  (line numbers in §3).
- Compile+run probe on x86_64 (`sizeof`/`offsetof`/byte dump of a filled
  struct, `sigemptyset`/`sigfillset`/`sigaddset` macros): confirms
  `sizeof(sigset_t)=4`, `sizeof(struct sigaction)=16`, offsets 0/8/12.
  The same probe compiled for arm64 (identical results by construction —
  the struct definition has no arch conditional and both targets are LP64
  with 8-byte pointers; the arm64 binary itself cannot execute on this
  x86_64 host: `bad CPU type in executable`).
- Behavioural probes (§5) ran the host libSystem `signal()`/`sigaction()`
  in a throwaway process and recorded exactly what queries/`oldact` return.
  Where a rule below is empirical rather than in a header, it is marked
  *(probed, 15.8.5)*.

## 2. The layout (16 B)

From `sys/signal.h:269-290`:

```c
union __sigaction_u {                       /* 8 B on LP64: one pointer */
    void (*__sa_handler)(int);
    void (*__sa_sigaction)(int, struct __siginfo *, void *);
};
struct sigaction {                          /* user template: sigaction() */
    union __sigaction_u __sigaction_u;      /* @0  handler            */
    sigset_t            sa_mask;            /* @8  mask to apply      */
    int                 sa_flags;           /* @12 see SA_* below     */
};
#define sa_handler    __sigaction_u.__sa_handler
#define sa_sigaction  __sigaction_u.__sa_sigaction
```

| Offset | Size | Field | Notes |
|---:|---:|---|---|
| 0 | 8 | `__sigaction_u` (handler) | `sa_handler` **or** `sa_sigaction` — same slot; which prototype applies is decided by the stored `SA_SIGINFO` bit (§3.2), not by anything in the pointer. |
| 8 | 4 | `sa_mask` (`sigset_t`) | Signals blocked while the handler runs (in addition to the delivered signal itself, unless `SA_NODEFER`). |
| 12 | 4 | `sa_flags` (`int`) | `SA_*` bits, §3.2. |
| — | **16 total, align 8** | | No tail padding: 8 + 4 + 4 = 16. Reading/writing a guest `sigaction` is exactly one 16-byte `rd_mem`/`wr_mem`. |

**Trap: the kernel template is not this struct.** `struct __sigaction`
(`sys/signal.h:276`, “Kernel user boundary”) inserts a trampoline pointer:

```c
struct __sigaction { /* kernel-only, 24 B: handler@0, sa_tramp@8, mask@16, flags@20 */ };
```

Host libSystem's `sigaction()` wrapper builds this internally from the 16 B
user struct. An intercept must **only ever read/write 16 B** of guest memory
and must never fabricate or expose the 24 B kernel form to the guest. (For
reference, Linux/glibc `struct sigaction` is a different, larger struct —
irrelevant here; never apply Linux sizes or offsets.)

## 3. Constants

### 3.1 `sigset_t` — 4 B (`sys/_types.h:85`, `sys/_types/_sigset_t.h:31`)

```c
typedef __uint32_t __darwin_sigset_t;
typedef __darwin_sigset_t sigset_t;         /* sizeof = 4, align = 4 */
```

It is a plain bitmask, one bit per signal number: bit `n-1` ⇔ signal `n`
(`signal.h:117-126`, inline in the header, so guest code that calls
`sigaddset` etc. may execute these as raw guest-memory ops with no import
at all — but an intercept that touches a set must use the same encoding):

| Operation | Expansion (guest-visible effect) |
|---|---|
| `sigemptyset(s)` | `*s = 0` |
| `sigfillset(s)` | `*s = ~(sigset_t)0` = `0xFFFFFFFF` (all 32 bits, incl. unused: `__DARWIN_NSIG=32`, valid signals 1–31) |
| `sigaddset(s,n)` | `*s \|= (1 << (n-1))`, guarded: `n > 32` adds nothing |
| `sigdelset(s,n)` | `*s &= ~(1 << (n-1))` |
| `sigismember(s,n)` | `(*s & (1 << (n-1))) != 0` |

Example (probed): `sigaddset` of `SIGINT`(2) and `SIGTERM`(15) gives mask
`0x4002`. Note `sigfillset`'s all-ones value is *not* what comes back from
an `oldact` query — see the `SIGKILL`/`SIGSTOP` bit stripping in §4.

### 3.2 `SA_*` flags (`sys/signal.h:298-314`)

| Flag | Value | Meaning (header comment) |
|---|---:|---|
| `SA_ONSTACK` | `0x0001` | take signal on signal stack |
| `SA_RESTART` | `0x0002` | restart system on signal return |
| `SA_RESETHAND` | `0x0004` | reset to `SIG_DFL` when taking signal (honoured, but *not reported* — §4) |
| `SA_NOCLDSTOP` | `0x0008` | do not generate `SIGCHLD` on child stop (only meaningful/reported for `SIGCHLD`) |
| `SA_NODEFER` | `0x0010` | don't mask the signal we're delivering |
| `SA_NOCLDWAIT` | `0x0020` | don't keep zombies around (only meaningful/reported for `SIGCHLD`) |
| `SA_SIGINFO` | `0x0040` | handler is `sa_sigaction(int, siginfo_t*, void*)`, not `sa_handler(int)` |
| `SA_USERTRAMP` | `0x0100` | Darwin-only (non-POSIX guard): do not bounce off kernel's sigtramp |
| `SA_64REGSET` | `0x0200` | Darwin-only: 64-bit register set for `SA_SIGINFO` handler in 32-bit space |

`SA_USERSPACE_MASK = 0x007F` (`ONSTACK|RESTART|RESETHAND|NOCLDSTOP|NODEFER|
NOCLDWAIT|SIGINFO`, `sys/signal.h:314`) — “the only bits we support from user
space, the rest are for kernel use only”. Bits outside it (`0x0080`,
`0x0100`, `0x0200`, …) are accepted silently on install and dropped (§4).

### 3.3 Handler sentinels (`sys/signal.h:131-134`)

| Name | Value (as pointer) | Role |
|---|---|---|
| `SIG_DFL` | `(void(*)(int))0` | default action |
| `SIG_IGN` | `(void(*)(int))1` | ignore the signal |
| `SIG_HOLD` | `(void(*)(int))5` | `sigset()`-family only; chosen to avoid `KERN_SIG_*` values — not a storable disposition for `sigaction()` |
| `SIG_ERR` | `(void(*)(int))-1` = `0xFFFF…FFFF` | **error return** of `signal()`/`sigset()` only (`BADSIG` is an alias, `:380`). As an *installed handler* it is accepted and stored verbatim by Darwin *(probed)* — see §4.3 |
| `SIG_BLOCK` / `SIG_UNBLOCK` / `SIG_SETMASK` | 1 / 2 / 3 | `how` for `sigprocmask`/`pthread_sigmask` (`:319-321`) |

Signal numbers run 1–31 (`NSIG = __DARWIN_NSIG = 32` counting 0, `:76-79`);
`SIGKILL`=9 and `SIGSTOP`=17 can neither be caught nor ignored.

## 4. `oldact` fill semantics — what the intercepts must write back

### 4.1 Registry and the reporting mask

One process-wide entry per signum 1–31, initialised to the never-installed
state *(probed: a fresh query returns handler=0, mask=0, flags=0)*:

```c
typedef struct { uint64_t handler; uint32_t mask; int32_t flags; } TlGuestSigAction;
static TlGuestSigAction g_guest_sa[32];   /* zero-init = SIG_DFL everywhere */
```

Store the guest's 16 B **verbatim** (handler bits, mask, flags) — verbatim
storage is what makes delivery semantics (`SA_RESETHAND` reset, `SA_SIGINFO`
prototype, `SA_NODEFER`) and bit-exact round-trips possible. Darwin filters
only at *report* time, and the intercept must apply the same filter when
filling `oldact` *(all probed on 15.8.5, §5)*:

```c
/* what a query / oldact write-back must contain for entry e of signum n: */
reported.handler = e.handler;                                  /* verbatim: 0, 1, -1, guest VA all round-trip */
reported.mask    = e.mask & ~0x00010100u;                      /* SIGKILL bit (1<<8) | SIGSTOP bit (1<<16) cleared */
reported.flags   = e.flags & (SA_ONSTACK | SA_RESTART | SA_NODEFER | SA_SIGINFO
                              | (n == SIGCHLD ? SA_NOCLDSTOP | SA_NOCLDWAIT : 0));
                   /* = e.flags & 0x53, or & 0x7B for SIGCHLD */
```

Consequences worth knowing before implementing:

- `SA_RESETHAND` (0x4) is stripped from every report, yet still takes
  effect: after delivery of a `RESETHAND` handler the registry handler
  becomes `SIG_DFL` while the other stored bits survive (probed:
  post-delivery query shows `handler=0, flags=0x2`). So: keep it in the
  stored flags for the delivery layer, hide it in reports.
- `SA_NOCLDSTOP`/`SA_NOCLDWAIT` report back only for `SIGCHLD`; installed
  on any other signal they vanish from the report (their delivery effect is
  `SIGCHLD`-scoped anyway).
- A `sigfillset` mask queried back reads `0xFFFEFEFF`, not `0xFFFFFFFF`.
- `SA_USERTRAMP`, `SA_64REGSET`, and any unknown bit (e.g. installed
  `0x8000`, or `-1` → reported `0x53`) never report back. No error is
  raised for them at install time.

### 4.2 `sigaction(signum, act, oldact)` intercept

Registers in guest ABI: `x0=signum`, `x1=act*`, `x2=oldact*`; returns 0 on
success (`pc = strip_pac(x30)` per tl convention).

1. **Validate first.** If `signum < 1 || signum >= 32 || signum == SIGKILL
   || signum == SIGSTOP`: return `-1`, guest errno `EINVAL` (22), and touch
   **neither** the registry **nor** `*oldact` (probed: a `0xAA`-sentinel
   `oldact` is byte-identical after every failing call).
2. **Copy in before anything else.** If `x1 != 0`, `rd_mem` the full 16 B
   from guest `x1` into a host-side temp. No field validation: any 64-bit
   handler (including `SIG_ERR` = −1), any mask, any flags word is accepted
   and stored verbatim. (Aliasing safety, §4.4, depends on this ordering.)
3. **Snapshot previous.** `prev = g_guest_sa[signum]` — taken *before* the
   update, so `oldact` always receives the disposition in force *before*
   this call, never the new one.
4. **Install.** If `x1 != 0`, `g_guest_sa[signum] = temp`; then apply the
   host-side half-forwarding rules of `agents-node/13-signals.md` §4.3
   (forward only code-less dispositions `SIG_DFL`/`SIG_IGN` to the host,
   keep tl's own `SIGSEGV`/`SIGBUS` fault handler, never install a guest
   VA with the host kernel). Forwarding must use a *host* struct built
   from the reported-mask form of §4.1, never the guest bytes directly.
5. **Write `oldact` last.** If `x2 != 0`, `wr_mem` the 16 B
   `reported(prev)` (§4.1) to guest `x2` — all 16 bytes (handler @0,
   mask @8, flags @12), including when `x1 == NULL` (pure query) and when
   both pointers are non-NULL. If `x2 == 0`, write nothing.
   `sigaction(n, NULL, NULL)` is a successful no-op returning 0 (probed).

### 4.3 `signal(signum, handler)` intercept

`signal()` has no `oldact` out-parameter; the previous handler is the
return value (`x0`). Its storage synthesis is fixed *(probed for DFL, IGN,
custom, and even `SIG_ERR`-as-handler inputs — identical every time)*:

1. Validate `signum` exactly as in §4.2 step 1, except failure returns
   `SIG_ERR` (`(uint64_t)-1`) in `x0` with errno `EINVAL`, registry
   untouched. (Probed: `signal(0, h)`, `signal(SIGKILL, h)`, `signal(32, h)`
   all return `SIG_ERR`.)
2. `prev = g_guest_sa[signum].handler` (raw stored bits).
3. Install the BSD synthesis: `g_guest_sa[signum] = {handler = x1 verbatim,
   mask = 0, flags = SA_RESTART}`. This is Darwin's BSD `signal()`
   semantics: handler persists across deliveries (no `SA_RESETHAND`),
   restarts interrupted calls, and the signal itself is blocked during the
   handler (kernel behaviour, delivered by the delivery layer).
4. Half-forward to the host exactly as §4.2 step 4 (`DFL`/`IGN` only).
5. `x0 = prev`, `pc = strip_pac(x30)`. `prev` is returned **raw**: if the
   previous disposition was installed via `sigaction` with `SA_SIGINFO`,
   its 3-argument function pointer comes back as a plain 1-argument
   handler (probed), and if it was `SIG_ERR` it comes back as `SIG_ERR` —
   indistinguishable from the error case, exactly as on Darwin.

Corollary the registry must honour: the two entry points are
interchangeable views of one registry. A handler installed by `signal()`
queries back through `sigaction(oldact)` as `{handler, mask=0,
flags=SA_RESTART}` (probed, incl. for `signal(n, SIG_IGN)` →
`{1, 0, 0x2}`), and a `signal()` call after a `sigaction()` install wipes
the previous mask/`SA_SIGINFO` by re-synthesising (§4.3 step 3). One
registry, two writers — never a separate “signal table”.

### 4.4 Aliasing: `act == oldact`

POSIX permits the same guest address for both pointers, and Darwin handles
it by copying the new action in first and the old action out afterwards
(probed: after `sigaction(n, &a, &a)` with `a` preset to a new
`SA_SIGINFO` action, the memory holds the *previous* action and a later
query shows the new one). The §4.2 ordering (copy-in → snapshot →
install → copy-out of the snapshot) reproduces this with no special case.
Writing `oldact` before reading `act` would be a bug.

### 4.5 What is *not* filled

- On any error (§4.2/§4.3 step 1) nothing is written anywhere guest-visible:
  no partial `oldact`, no registry change. (A faulting guest `act`/`oldact`
  pointer takes tl's existing `rd_mem`/`wr_mem` fault path, as for every
  other import — not a signal-semantics question.)
- `oldact` is never filled from the *host* kernel's disposition for the
  signum. tl's own host handlers (fault handler §4.6 of agents-node/13,
  §5 below) must not leak into guest-visible state; the registry is the
  only source of truth, including for `SIGSEGV`/`SIGBUS` queries.

## 5. Probe evidence (host libSystem, macOS 15.8.5, x86_64)

Throwaway probes (not checked in) against the native `signal`/`sigaction`,
each in a fresh process; `mask`/`flags` shown hex.

| # | Experiment | Observed |
|---|---|---|
| 1 | Query never-touched `SIGUSR1` | `handler=0 mask=0 flags=0`, rc 0 |
| 2 | `signal(USR1, h1)` → query via `sigaction(NULL,&cur)` | prev returned `0`; query `handler=h1 mask=0 flags=0x2` |
| 3 | `sigaction(USR1, {h2(siginfo), mask=SIGINT\|SIGTERM, FLAGS=SIGINFO\|RESTART\|NODEFER}, &old)` after #2 | rc 0; `old = {h1, 0, 0x2}`; query `={h2, 0x4002, 0x52}` |
| 4 | `signal(USR1, h1)` after #3 | returns `h2` raw (the `SA_SIGINFO` fn as plain handler); query `={h1, 0, 0x2}` |
| 5 | `signal(USR2, SIG_IGN)` → `sigaction(USR2, DFL-act, &old)` | query `={1, 0, 0x2}`; `old={1, 0, 0x2}` |
| 6 | `sigaction` with signum 0 / 32 / `SIGKILL` / `SIGSTOP`, sentinel `oldact` | all rc −1, errno `EINVAL`(22), sentinel bytes untouched |
| 7 | Install handler=`SIG_ERR` via `sigaction`, then via `signal` | both accepted silently; query shows `handler=0xFFFF…FFFF`; flags synthesised `0x2` for the `signal()` install; a following `signal()` returns that `SIG_ERR` as “previous” |
| 8 | `signal()` synthesis for `SIG_DFL`, `SIG_IGN`, custom, `SIG_ERR` inputs | always `{handler=input, mask=0, flags=SA_RESTART}`; `signal(bad)` → `SIG_ERR` |
| 9 | Install flags `0x82`, `0x102` (`USERTRAMP`), `0x202` (`64REGSET`), `0x7FF`, `0x8000`, `0xFFFF…` on `SIGUSR1`/`SIGINT` | queries return `flags & 0x53` (e.g. `0x7FF`→`0x53`, `-1`→`0x53`, `0x8000`→`0`) |
| 10 | Same flag sweep on `SIGCHLD` | queries return `flags & 0x7B` (`NOCLDSTOP`/`NOCLDWAIT` kept); `RESETHAND` still hidden (`0x2E`→`0x2A`) |
| 11 | Install `SA_RESETHAND\|SA_RESTART`, raise, query | pre-delivery query `flags=0x2` (bit hidden); handler ran; post-delivery query `handler=0 (SIG_DFL) flags=0x2` — reset honoured, remaining bits retained |
| 12 | Install `sigfillset` mask | query `mask=0xFFFEFEFF` (`SIGKILL`/`SIGSTOP` bits cleared) |
| 13 | `sigaction(n, &a, &a)` aliasing | memory ends holding the *old* action; query shows the *new* one |
| 14 | `sigaction(n, NULL, NULL)` | rc 0, no-op |

## 6. Acceptance fixtures for the implementer

A test that installs a throwaway probe binary's worth of cases headlessly
(same experiments as §5, but through tl's intercepts against a guest
binary) must show, byte-for-byte at the guest pointers:

1. **Layout:** guest writes `{handler=h, mask=0xDEADBEEF, flags=0x1234}` at
   a known address; intercept's `rd_mem` yields those fields at offsets
   0/8/12 and `sizeof` seen by guest code is 16; a subsequent pure-query
   `oldact` returns `mask=0xDEADBEEF & ~0x10100`, `flags=0x1234 & 0x53`
   (`0x12`).
2. **Round-trip:** `sigaction` install then query (or install with
   `oldact`) returns the previous entry through `reported()` (§4.1) for
   each of: never-installed, `signal()`-installed, `SIG_IGN`,
   `SA_SIGINFO`, `SA_RESETHAND`, `SIGCHLD`+`NOCLD*` cases.
3. **Errors:** signums 0, 32, −1 (as unsigned guest `int`), `SIGKILL`,
   `SIGSTOP` → `sigaction` −1/`EINVAL` with sentinel `oldact` intact;
   `signal` → `SIG_ERR`; registry unchanged (follow-up query proves it).
4. **Interop:** `signal()` after `sigaction(SA_SIGINFO)` returns the raw
   fn pointer and re-synthesises `{handler, 0, SA_RESTART}`; and vice versa.
5. **Aliasing & nulls:** `act==oldact` (§4.4); `act=NULL` query;
   `oldact=NULL` install-only; both NULL no-op.
6. **No host leak:** after any of the above for `SIGSEGV`/`SIGBUS`, tl's
   host fault handler is still the installed host disposition (querying
   the *host* still shows tl's handler), while the guest query shows the
   guest registry entry.

## 7. Scope boundaries

- **In scope here:** bytes, offsets, constants, registry shape, `oldact` /
  return-value fill rules, and the reporting mask.
- **Out of scope (owned by `agents-node/13-signals.md`):** pending/blocked
  masks and `sigprocmask`/`pthread_sigmask` emulation, host self-pipe
  handler, delivery safe-points, `SA_RESETHAND` reset *execution* (this doc
  only specifies that the stored bit must be retained and its report
  hidden), `sigaltstack`/`SA_ONSTACK` delivery, `kill`/`raise` interception.
- **`sigset()` / `bsd_signal()` / `sigvec()`:** not specified here. Note
  only that `sigvec`'s struct is coincidentally also 16 B
  (handler @0, `int sv_mask` @8, `int sv_flags` @12, `sys/signal.h:348`)
  with `SV_*` aliases (§3.2 values reused) — if a later agent intercepts
  it, the mask field is a plain `int`, not a `sigset_t`, and must not be
  fed through §4.1's mask stripping blindly. `sigset()`'s System-V
  hold semantics (`SIG_HOLD`) differ from BSD `signal()` and need their
  own synthesis rule before interception.
