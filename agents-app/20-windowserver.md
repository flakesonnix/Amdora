# 20 — Connecting to WindowServer: session, Mach bootstrap, SkyLight (CGS/SLS), and identity restrictions

**Verdict up front:**

- Connecting to WindowServer needs **no entitlement, no bundle, and no code
  signature** at the Mach/SkyLight layer. Empirically on macOS 15.8.5 (below),
  a completely unsigned, non-bundle CLI binary — and an ad-hoc-signed copy —
  both looked up the service, opened an `SLS` connection, created a visible
  AppKit window (window numbers 1270, 1272, 1278, …), and released cleanly.
- What it *does* need is (1) a process whose kernel **audit token belongs to
  the console user / active Aqua session**, (2) the right to `mach-lookup`
  the WindowServer services in the launchd bootstrap namespace
  (`com.apple.windowserver` historically; `com.apple.windowserver.active`
  is the name SkyLight actually gates on in 15.8.5), and (3) the SkyLight
  client library (or AppKit/CoreGraphics, which link it).
- The catch is **identity, not access**: an unsigned/non-bundle client is
  attributed to the host machine as its executable basename, inherits its
  *launcher's* TCC responsibility instead of earning its own, and cannot
  present a bundle ID, icon, activation policy, or LaunchServices identity.
  On Apple Silicon an unsigned client additionally cannot `exec` at all.
- **Historical CGS documentation is a trap on modern macOS.**
  `CGSConnectToWindowServer` and `CGSDefaultConnection` no longer exist
  (2015+-era headers lie); `CGS*` names survive only as CoreGraphics
  *re-export aliases* of SkyLight `SLS*` symbols; and the classic one-argument
  `CGSNewConnection(&cid)` prototype **segfaults our probe** — the verified
  modern form on 15.8.5 is two arguments (§5).
- SIP does not block a normal client and must never be touched to make one
  work. TCC does not gate *connecting or creating your own windows*; it
  gates capturing other apps' windows, listening to/posting events, and
  accessibility — attributed to the responsible process, which for a
  directly-exec'd unsigned binary is its parent chain, not itself (§8).

This document is the WindowServer-connection companion to
`agents/17-frameworks-gui.md` (§5) and the signing/TCC analysis in
`agents/14-signing-sandbox.md` (§6, §8–9). It answers exactly one question:
*what must be true of a process for WindowServer to accept its connection,
and what breaks for unsigned / non-bundle / translated processes?*

---

## 0. Empirical basis (read this before trusting any claim below)

All behavioural claims marked **(measured)** were reproduced on the test
machine with throwaway probes in `/tmp/wsprobe/`, each run under a
`perl -e 'alarm N'` watchdog (10–15 s). No system files were modified
(`launchctl bootstrap` test jobs were booted out / removed; the one
`launchctl submit` job was removed).

| Fact | Value |
|---|---|
| Host | Intel Mac, macOS **15.8.5 (24H350)**, x86_64, i7-9750H |
| User | `lucy` (uid 501) |
| WindowServer | pid 157, user `_windowserver`, parent launchd |
| SIP | `csrutil status` → **unknown (Custom Configuration)**: Apple Internal disabled, Kext Signing disabled, **Filesystem Protections disabled**, Debugging Restrictions enabled, DTrace enabled, NVRAM enabled, BaseSystem Verification enabled |

Caveat: this is a developer machine with a custom SIP configuration, so
“works here” must be re-verified on a stock-SIP machine, and on Apple
Silicon, before shipping. None of the *connection* path used a
SIP-disabled feature (no injection into, debugging of, or patching of
WindowServer was attempted), but the caveat stands and is flagged where
relevant.

Probes used (all in `/tmp/wsprobe/`, rebuildable from the snippets quoted
in §3/§5/§7):

| Probe | What it tested |
|---|---|
| `probe.c` | `task_get_bootstrap_port` + `bootstrap_look_up(name)` for arbitrary names |
| `probe3.c` | `dlopen(SkyLight)` + `dlsym` census; stages 1/4 = `SLSMainConnectionID` / `SLSDefaultConnectionForThread`; stage 2 = legacy 1-arg `SLSNewConnection` |
| `probe4.c` / `probe5.c` | `SLSNewConnection` arity/argument trials (isolated processes) |
| `probe6.c` | Connection lifecycle: main-cached, new-distinct, release, re-create |
| `probe7.c` | `dladdr` resolution of `CGS*` vs `SLS*` symbols |
| `appkit_probe.m` / `appkit_long.m` | Real AppKit window creation from unsigned & ad-hoc binaries; owner attribution via window list |
| `winlist_probe.c` | `CGPreflight*Access`, `CGGetActiveDisplayList`, `CGWindowListCopyWindowInfo` |
| `d.ws.sb`, `d.ws2.sb`, `d.active.sb` | Seatbelt profiles denying specific `mach-lookup` names |

---

## 1. The server: a system daemon, not a per-user service

WindowServer on this machine:

- Executable: `/System/Library/PrivateFrameworks/SkyLight.framework/Versions/A/Resources/WindowServer -daemon`
  (universal x86_64 + arm64e; `codesign`: identifier `com.apple.WindowServer`,
  platform identifier, `library-validation` flag, Apple-signed). Note the
  framework directory on disk contains only `Resources/` +
  `_CodeSignature/` — the **SkyLight library binary itself lives only in
  the dyld shared cache** (`dyld_shared_cache_x86_64h` under
  `/System/Volumes/Preboot/Cryptexes/OS/System/Library/dyld/`). Any design
  that assumes “open the SkyLight file” is already wrong (§4).
- launchd label: **`com.apple.WindowServer`** (capital W/S) —
  `/System/Library/LaunchDaemons/com.apple.WindowServer.plist`,
  `type = LaunchDaemon`, domain **system**, `POSIXSpawnType = Interactive`,
  running as `_windowserver`. `launchctl print gui/501/com.apple.windowserver`
  → *“Bad request. Could not find service”* **(measured)** — it is *not*
  registered in the `gui/<uid>` domain.
- Mach services it advertises (`launchctl print system/com.apple.WindowServer`,
  endpoints section; `hide` = launchd visibility flag):

  | Mach service name | hide | Notes |
  |---|---|---|
  | `com.apple.windowserver` | 0 | Legacy/public name; resolves for raw lookup (§3) |
  | `com.apple.windowserver.active` | 1 | `HideUntilCheckIn`; **the name SLS connection creation actually gates on in 15.8.5** (§6) |
  | `com.apple.windowserver.watchdog` | 1 | Watchdog |
  | `com.apple.CARenderServer` | 1 | CoreAnimation render server |
  | `com.apple.CoreDisplay.master` / `.Notification` | 1 | Display configuration |
  | `com.apple.VirtualDisplay`, `com.apple.SpatialConnect.host` | 1 | |
  | `com.apple.iohideventsystem` | 0 | HID event system |

  Every one of these resolved with `bootstrap_look_up` → `kr=0` from an
  unsigned process in our tests (names in the table above, probe run
  2026-12-26) **(measured)**. `hide=1` does **not** mean ACL-denied to
  clients; it means launchd hides the endpoint until check-in.

- Names are **case-sensitive**: `com.apple.WindowServer` (the launchd
  label) and `COM.APPLE.WINDOWSERVER` both return `kr=1102`
  (unknown service), while `com.apple.windowserver` returns `kr=0`
  **(measured)**. Do not confuse the label with the Mach service name.

Mach port numbers in probe output (`bp=0xb03`, `port=0xe03`, …) are
**per-process namespace slots** and vary run to run; they carry no meaning
outside the process that obtained them.

---

## 2. Prerequisite 1: the right session (audit token, not environment)

A client must be a process in a session WindowServer will composite for.
The model:

- At login, `loginwindow` creates the **GUI (Aqua) domain**:
  `launchctl print gui/501` → `type = login`, `session = Aqua`,
  `asid = 100003`, `creator = loginwindow`, security context uid 501 /
  asid 100003 **(measured)**. Corresponding user domain:
  `user/501` (`session = Background`, `gui asid = 100003`, own asid
  100024). GUI processes inherit `SECURITYSESSIONID` in their environment
  (`186a3` in our shell) — cosmetic; the kernel credential that matters
  is the **audit token** attached by the kernel to every Mach message,
  which the client cannot forge (§2.1).
- WindowServer is a *system* daemon serving the **console** Aqua session.
  When SkyLight handshakes, the resulting connection is bound
  server-side to the client's audit token (uid, session/ASID, pid). A
  window created on that connection can only appear in that session.

### 2.1 What we measured — and the misconception it kills

The folk rule “only processes launched from the GUI/Terminal can connect”
is **false as stated** on a single-console machine **(measured)**:

| Launch context | `bootstrap_look_up` | `SLSMainConnectionID()` | AppKit window |
|---|---|---|---|
| GUI shell (descendant of Terminal/OpenCode, `SECURITYSESSIONID` set) | `kr=0` | cid ≈ 300k–480k | number ≠ 0, visible |
| Same binary via `launchctl bootstrap gui/501` job | `kr=0` | cid = 314639 | number = 1278, visible |
| Same binary via `ssh lucy@127.0.0.1` (no `SECURITYSESSIONID`, new SSH session) | `kr=0`, `bp=0xb03` | cid = 441771; `SLSNewConnection(0,&cid)` → `r=0` | number = 1285, visible |

So the true requirement is narrower and kernel-level: **the client's
audit token uid must be the console session's uid, in the active console
session.** Same-uid SSH works because macOS has one console session per
user (not a Linux-style display-per-connection); the SSH process is a
different audit session but still uid 501, and WindowServer composites
for uid 501's console session. This is also why `ssh host open -a …`
appears on the local display on stock macOS.

**Untested here (no root; `sudo -n` requires a password):** a root/system
daemon, a different uid, a `Background`-session daemon, or a
Fast-User-Switching background session. By the Aqua model these fail to
get a usable connection / visible windows (a daemon's bootstrap lookup
of a system service may still *resolve* — resolution ≠ session rights).
Any TranslationLayer design that assumes “daemon-context ⇒ WindowServer
works” or “SSH ⇒ WindowServer impossible” is wrong in opposite directions;
test on the target configuration.

### 2.2 The bootstrap port itself

Standard pattern (all probes): `task_get_bootstrap_port(mach_task_self(), &bp)`
succeeded (`kr=0`) in every context above. The bootstrap port is how the
client reaches launchd's namespace hierarchy (user → gui → system);
because WindowServer's services are registered in the **system** domain,
lookup succeeds from GUI, SSH, and user-domain contexts alike. A process
whose bootstrap port is disconnected (sandbox-customised, or a
`bootstrap_checkin` context with a private namespace — §6) gets
`kr=1100`/denied instead.

---

## 3. Prerequisite 2: Mach bootstrap lookup (the raw connection)

Minimal verified code (`probe.c`, unsigned build):

```c
#include <mach/mach.h>
#include <servers/bootstrap.h>   /* bootstrap_look_up */
mach_port_t bp = MACH_PORT_NULL, port = MACH_PORT_NULL;
task_get_bootstrap_port(mach_task_self(), &bp);          /* kr=0 */
bootstrap_look_up(bp, "com.apple.windowserver", &port);  /* kr=0, send right */
```

Measured results:

| Lookup | Result |
|---|---|
| `com.apple.windowserver` (GUI / SSH / gui-domain job) | `kr=0`, valid send right |
| `com.apple.windowserver.active`, `.watchdog`, `com.apple.CARenderServer`, `com.apple.CoreDisplay.master`, `com.apple.iohideventsystem` | all `kr=0` |
| `com.apple.WindowServer` (label case), `COM.APPLE.WINDOWSERVER` | `kr=1102` (`BOOTSTRAP_UNKNOWN_SERVICE`), port `MACH_PORT_NULL` |
| `com.apple.nonexistent.wsprobe` | `kr=1102`, `MACH_PORT_NULL` |
| `com.apple.windowserver` under Seatbelt `deny mach-lookup` (§6) | `kr=1100` (not-privileged/denied), `MACH_PORT_NULL` |

Notes:

- The returned right is a **send right to WindowServer's port in the
  caller's port namespace**. It is not a capability that can be passed
  around as a number; other processes cannot use your port name.
- Look up **both** names if you roll your own client: the legacy
  `com.apple.windowserver` still resolves, but on 15.8.5 SkyLight's own
  connection creation gates on `.active` (§6). Raw lookup success of the
  legacy name alone does **not** imply `SLS` success.
- Do not send hand-crafted Mach messages to this port. The CGS/SLS
  wire protocol (message IDs, inline data, reply handlers, notify
  ports) is implemented by the SkyLight client library; reimplementing
  it is undocumented, version-fragile, and unnecessary — link/dlopen
  SkyLight (§4) or use AppKit.

---

## 4. Prerequisite 3: the SkyLight client library

SkyLight is a **private** framework:
`/System/Library/PrivateFrameworks/SkyLight.framework`. Facts that shape
any client design **(measured)**:

- **No on-disk library binary, no SDK headers.** The framework directory
  holds `Resources/` (including the `WindowServer` daemon binary) and
  `_CodeSignature/` only; there is no `Versions/A/SkyLight` file and no
  `Headers/` directory. The library exists as a dyld-shared-cache image
  (inspect it with `dyld_info -exports/-segments <framework path>` —
  dyld resolves the cache). SDK CoreGraphics headers contain no
  `CGS*`/`SLS*` connection declarations (grep clean).
- **Everyone links it anyway**: `dyld_info -linked_dylibs AppKit` lists
  SkyLight directly; CoreGraphics lists it as an *upward* link. Normal
  AppKit/CG clients never name it.
- **`CGS*` = re-export aliases of `SLS*`.** SkyLight itself exports
  `SLS*` names (≈1407 `_SLS*` exports; only 2 accidental `CGS` substrings
  in display-mode names). CoreGraphics re-exports them under `CGS*`
  names, e.g. `[re-export] _CGSNewConnection (_SLSNewConnection from SkyLight)`,
  `_CGSMainConnectionID`, `_CGSDefaultConnectionForThread`,
  `__CGSDefaultConnection` (1026 `CGS` lines in CoreGraphics' export
  list). `dladdr` on a `CGSNewConnection` pointer reports the SkyLight
  image with symbol name `SLSNewConnection` **(measured, `probe7.c`)** —
  one implementation, two spellings.
- **Loading it needs no entitlement.** `dlopen(SkyLight, RTLD_NOW|RTLD_GLOBAL)`
  succeeded in an unsigned process (handle non-NULL, no error) **(measured)**.
  Library validation (only enforced for Hardened-Runtime processes)
  *permits* SkyLight because it is an Apple platform binary — validation
  restricts loading non-Apple/non-Team dylibs, not loading SkyLight.
  Conversely, a private-framework dependency is a compat risk (no stable
  ABI promise; Apple can reshuffle exports between releases — §5's
  signature trap is exactly this), so pin and re-verify per OS release.

---

## 5. Connection APIs: the verified modern surface (and the crash)

All `SLS*` connection functions take/return a server-assigned
**connection ID** (`SLSConnectionID`, a 32-bit handle ≈ 3×10⁵–5×10⁵ in our
runs). The ID is a SkyLight-internal index into the client's
cid→Mach-port table; it is **not** a Mach port name and is meaningless
in another process. Every window/display call takes a cid as (effectively)
its first context argument.

### 5.1 Symbol census on 15.8.5 (x86_64, via SkyLight handle)

| Symbol | `dlsym` result | Meaning |
|---|---|---|
| `CGSConnectToWindowServer` | **NULL** | Pre-10.4-era entry point; gone. Headers/old code referencing it are broken. |
| `CGSDefaultConnection` | **NULL** | Gone. Use `*MainConnectionID` / `*DefaultConnectionForThread`. |
| `CGSNewConnection` / `SLSNewConnection` | present, **same address** (`…8cbf`) | Create a new connection. Modern signature §5.2. |
| `CGSReleaseConnection` / `SLSReleaseConnection` | present, same address (`…a142`) | Close a connection; `r=0` on success. |
| `SLSMainConnectionID` (alias `CGSMainConnectionID`) | present (`…b6dd`) | Per-process main/default connection, created lazily. |
| `SLSDefaultConnectionForThread` (alias `CGSDefaultConnectionForThread`) | present (`…b72a`) | Per-thread default connection. |
| `__SLSDefaultConnection` | **NULL** via SkyLight handle | Internal; do not depend on it. |
| `SLSServerHasValidConnections`, `SLSConnectionHasValidPort`, `SLSConnectionGetPID`, `SLSRegisterConnectionNotifyProc`, … | present | Lifecycle/query surface (≈1407 `SLS*` exports total, incl. `SLSNewWindow`, `SLSReleaseWindow`, `SLSGetWindowBounds`, …). |

`dyld_info -exports` on SkyLight confirms the `SLS*` spellings are the
real exports (e.g. `_SLSNewConnection`, `_SLSMainConnectionID`,
`_SLSNewWindow`, `_SLSReleaseConnection`); the `CGS*` spellings are the
CoreGraphics re-exports of §4.

### 5.2 ⚠️ The `SLSNewConnection` signature trap (measured, do not skip)

The prototype in every old reverse-engineered header,
`CGError SLSNewConnection(SLSConnectionID *cid)`, **crashes on 15.8.5**:
our unsigned probe calling it with one pointer argument died with
SIGSEGV (exit 139), as did the `CGSNewConnection` spelling, a
zero-argument call, `(NULL)` second argument, and several other guesses.

Systematic isolated-process trials (`probe4.c`/`probe5.c`) found the
working form:

```c
/* VERIFIED on macOS 15.8.5 x86_64 only. Re-verify per OS release. */
typedef int (*SLSNewConnection_t)(unsigned long long ignored_legacy_arg,
                                  unsigned int *out_cid);
int r = new_connection(0, &cid);   /* r == 0, cid ≈ 3e5..5e5 */
```

- The **out-parameter is the second argument**. With `(&cid, &extra)`
  the first variable was untouched (`0xdeadbeef`) and `extra` received
  the cid; with `(anything, NULL)` the process segfaulted writing
  through the NULL/garbage second argument.
- The first argument's value was **ignored in every trial**:
  `0`, `1`, our pid, a stack pointer, our bootstrap port, `0xdeadbeef`
  all returned `r=0` with a fresh cid. Pass `0`; treat it as
  reserved/legacy. (It may be validated-and-replaced server-side rather
  than literally ignored — indistinguishable from outside, and not
  something to depend on beyond “pass 0”.)
- Failure form: `r=1000` (`kCGErrorFailure`-family), `*out_cid = 0`
  (observed under the §6 sandbox denial). Check both `r` and `cid`.

The safe, signature-stable entry points are the parameterless ones:

```c
SLSConnectionID cid = SLSMainConnectionID();            /* 0 only on failure */
SLSConnectionID tc  = SLSDefaultConnectionForThread();
SLSReleaseConnection(cid);
```

### 5.3 Lifecycle (measured, `probe6.c`)

```
Main twice: 423775 423775 same=1                 /* cached per-process */
New twice:  r=0 cid=397531  r=0 cid=479243 distinct=1
release c=0 d=0 main-release=0
Main after release: 465099                       /* lazily re-created, NEW cid */
CGSNewConnection(0,&cid)/SLSReleaseConnection: r=0 (probe5, every variant)
```

- Multiple simultaneous connections per process are normal; each
  `SLSNewConnection` mints a distinct cid; the server reaps connections
  when the process dies (port-death notification), so leaked cids in a
  short-lived client are self-cleaning — still release explicitly.
- `SLSMainConnectionID()` failure sentinel is **`0`** (observed under
  sandbox denial, §6), not an error return.

### 5.4 After connecting: windows

AppKit (which itself drives SkyLight) from our unsigned and ad-hoc
binaries **(measured)**:

```
sharedApplication=0x… activationPolicy=2
window=0x… number=1270 visible=1 frame={{100,100},{320,228}}   /* unsigned */
window=0x… number=1272 visible=1 …                              /* ad-hoc */
window=0x… number=1278 visible=1 …                              /* gui launchd job */
window=0x… number=1285 visible=1 …                              /* via SSH */
```

A long-lived unsigned window (`appkit_long`, #1291) appeared in
`CGWindowListCopyWindowInfo` as `owner='appkit_long' title='WSProbeLongTitle'`
— owner attribution fell back to the executable basename (§7). Direct
SkyLight window APIs (`SLSNewWindow`, `SLSNewWindowWithOpaqueShape`,
`SLSReleaseWindow`, `SLSGetWindow*`, …) exist in the export list but
were not exercised beyond connection creation; the window/backing-store
protocol (IOSurface handles, Mach rights in messages) is exactly the
surface §9 says not to hand-roll.

---

## 6. Seatbelt/App Sandbox: one denied name ⇒ no connection

Custom Seatbelt profile experiments (`sandbox-exec -f`, 15.8.5) map
which lookup actually matters **(measured)**:

| Profile | Raw `bootstrap_look_up(com.apple.windowserver)` | `SLSMainConnectionID()` | `SLSNewConnection(0,&cid)` | AppKit window |
|---|---|---|---|---|
| none (baseline) | `kr=0` | cid ≠ 0 | `r=0`, cid ≠ 0 | number ≠ 0, frame as requested |
| deny global-name `com.apple.windowserver` | `kr=1100`, port NULL | **cid ≠ 0 (still works)** | `r=0`, cid ≠ 0 | — |
| deny global-name `com.apple.windowserver.active` | (irrelevant name) | **`0`** | **`r=1000`, cid `0`** | **number `0`, frame `{{-40,-200},…}`** |
| deny prefix `com.apple.windowserver` | denied | `0` | — | number `0`, frame `{{-40,-200},…}` |

Conclusions:

1. On 15.8.5, SkyLight connection creation gates on
   **`com.apple.windowserver.active`**, not the legacy name — denying
   `.active` alone kills it (`cid=0`/`r=1000`), denying the legacy name
   alone does not. Whether this is “try `.active`, never fall back” or
   an ordering detail visible only through Seatbelt is an inference;
   either way, **a client/broker that only ensures the legacy name is
   sandbox-allowed can still fail**, and any hand-rolled lookup must
   include `.active`.
2. Failure is **soft at the AppKit layer**: no crash, `NSWindow`
   allocates, but `[windowNumber] == 0` and the frame is offscreen —
   the classic black-/no-window symptom. A broker must assert
   `cid != 0` / window number `!= 0` after connect rather than trusting
   “no exception ⇒ connected”.
3. Stock **App Sandbox does not deny WindowServer** — sandboxed apps
   presenting windows is the normal case, and Apple's default profile
   includes the needed `mach-lookup` exceptions. The table above is a
   diagnostic tool, not a claim about App Sandbox. (For TranslationLayer:
   a sandboxed broker still needs a permissive-enough profile for
   `.active` + render-server services; a custom over-tight profile
   reproduces the `cid=0` failure exactly.)

---

## 7. Unsigned & non-bundle clients: what works, what degrades

Tested identities: (a) **unsigned** (`codesign`: “code object is not
signed at all”), (b) **ad-hoc** (`codesign -s -`, identifier = binary
name + hash, no Team ID). Neither had a `.app` bundle, `Info.plist`,
icon, or entitlements. Host is Intel, where unsigned x86_64 executables
run; on Apple Silicon an unsigned arm64 client cannot be exec'd by the
kernel at all (ad-hoc is the floor) — irrelevant to a *native broker*
(§9) but fatal to any “guest connects directly” idea on AS.

| Capability | Unsigned / ad-hoc non-bundle | Evidence |
|---|---|---|
| `bootstrap_look_up(com.apple.windowserver[.active])` | ✅ `kr=0` | §3 |
| `dlopen`/link SkyLight, AppKit, CoreGraphics | ✅ no entitlement needed; HR library-validation permits Apple platform libs | §4 |
| `SLSMainConnectionID`, `SLSDefaultConnectionForThread`, `SLSNewConnection(0,&cid)`, release | ✅ `r=0`, fresh cids | §5 |
| Create/order a visible window (via AppKit) | ✅ window numbers 1270–1303 across contexts | §5.4 |
| Display enumeration (`CGGetActiveDisplayList`) | ✅ `err=0`, count 1, main display id | `winlist_probe` |
| Window **owner name** in other clients' lists | ⚠️ executable basename (`'appkit_long'`) — no bundle ID, name, icon | §5.4 |
| App identity (Dock, Force Quit, menus, `NSBundle`, activation policy from plist, URL schemes, `LSUIElement`) | ❌ no `Info.plist` to read; generic process identity. `activationPolicy=2` (regular) was the default in our probe because nothing set otherwise | §5.4 probe |
| TCC identity of its own | ❌ attributed to **responsible process** (launcher chain), not to the binary (§8) | §8 measurement |
| Gatekeeper first-launch assessment | ⚠️ direct `exec` of a loose binary is not Gatekeeper-assessed like a quarantined `.app`; and TranslationLayer never execs the guest (agent 14 §2) — so “WindowServer accepted it” must never be read as “Apple vetted it” | agent 14 §7 |

Signed-but-non-bundle (Developer ID binary, no `.app`) improves TCC
attribution stability (identity = signing ID/Team + cdhash) but still
has no bundle resources/LaunchServices presence. Only a signed
**bundle** launched/registered via LaunchServices gets the full citizen
identity WindowServer/TCC/Dock expect.

---

## 8. SIP & TCC

### 8.1 SIP: not in the client's path — and never the fix

- SIP protects platform binaries and system locations (WindowServer
  itself: platform-signed, `library-validation`, in `/System` on the
  sealed volume). A client needs **no SIP change** to connect: lookup,
  SkyLight loading, and window creation are ordinary Mach IPC from an
  ordinary process. Our probes ran with no injection into, `DYLD_INSERT`
  into, task-attaching to, or patching of WindowServer.
- The corollary boundaries: you cannot (and must not try to) replace
  WindowServer, insert a dylib into it, or borrow a platform process's
  identity to gain/session-forge a connection. Under stock SIP +
  library validation those are correctly blocked; on this dev box SIP
  is in a custom, partially-disabled configuration (§0), so **do not
  cite this machine as evidence about SIP-blocked operations** — we did
  not attempt any.
- Red line (with agent 14 §13): never instruct users to
  `csrutil disable` / `spctl --master-disable` to make GUI translation
  “work”. If a design needs SIP weakened, the design is wrong.

### 8.2 TCC: gates capabilities around WindowServer, not the connection

WindowServer's own entitlements include
`com.apple.private.tcc.allow` for `kTCCServiceAccessibility`,
`ListenEvent`, `PostEvent`, `ScreenCapture`, plus
`com.apple.private.tcc.manager.check-by-audit-token` for the same
services **(measured: `codesign -d --entitlements` on the daemon)** —
i.e. the server itself asks TCC about the *client's audit token* for
sensitive operations. Client-side consequences, all measured with
`winlist_probe.c`:

| Operation | GUI-shell launch (unsigned) | SSH launch (unsigned) |
|---|---|---|
| `CGPreflightScreenCaptureAccess()` | `1` | `0` |
| `CGPreflightListenEventAccess()` | `1` | `0` |
| `CGPreflightPostEventAccess()` | `1` | `0` |
| `CGGetActiveDisplayList` | ✅ count 1 | ✅ count 1 |
| `CGWindowListCopyWindowInfo(kCGWindowListOptionAll)` | 95 windows; titles visible (e.g. Terminal window title) | 95 windows; **other apps' titles redacted** (absent), owner names still visible |
| Connect + create own window (§5.4) | ✅ | ✅ (TCC not required) |

Interpretation — the load-bearing point for TranslationLayer:

- **Responsible-process attribution.** TCC grants/prompts are keyed to
  the *responsible process* in the audit-token chain. A binary directly
  exec'd from a GUI terminal inherits the terminal/launcher chain's
  responsibility — our unsigned probe read `Preflight = 1` for all three
  services in the GUI shell not because the unsigned binary earned
  grants, but because its responsible ancestor already had them. Via
  SSH the responsible process is `sshd` (no grants): all `0`, titles
  redacted. (The probe did not print the responsible pid; which exact
  ancestor — Terminal vs. the agent host app — is not identified here,
  only that it is inherited, not self-earned.)
- A LaunchServices-launched signed bundle becomes its own responsible
  process; its TCC record is keyed by bundle ID + Team/signing identity
  (cdhash for ad-hoc/dev identities, which changes on every rebuild —
  grants orphan and re-prompt). An unsigned loose binary has no stable
  self-identity to key a prompt to in the first place.
- Therefore: **WindowServer connection and basic windows require no TCC
  grant for any identity; screen capture of others, event listen/post,
  and accessibility do.** A broker serving guests must treat every
  guest-triggered TCC-gated call as “prompt-as-us”, gate it behind
  explicit guest consent, and warn that granting the broker arms every
  guest (agent 14 §9). Never present a guest's identity to TCC/WS, and
  never claim guest-declared entitlements as granted.

---

## 9. Implications for TranslationLayer

1. **The guest cannot connect directly in v1, for reasons layered on
   top of everything above.** Even though a *native* unsigned binary
   connects fine, a translated arm64 guest (a) cannot call host SkyLight
   (ObjC/runtime split-brain, agent 17 §3; the only plausibly direct
   surface — pure-C `CGS` callers — still needs ABI marshaling and
   would hit §5.2's signature drift), (b) has no kernel identity of its
   own (its audit token is the interpreter's), and (c) on Apple Silicon
   couldn't exec unsigned anyway. “Our probe connected unsigned” proves
   the *broker* path is viable; it says nothing about guest-direct.
2. **Broker-process requirements (only viable GUI route, agent 17 §6.3):**
   a native, signed (Developer ID + Hardened Runtime for distribution;
   ad-hoc/dev for local builds), bundled helper that owns the SkyLight
   connection and all AppKit objects, talks schema-level IPC to the
   worker (never raw pointers/cids across processes — cids are
   process-local), asserts `cid != 0` after connect (§6), and passes
   `0` as `SLSNewConnection`'s legacy first argument while pinning the
   real signature per OS release with a startup probe (§5.2).
3. **Identity honesty:** WindowServer, TCC, Dock, and Force Quit will
   attribute broker windows to the *broker's* bundle/name. UI copy and
   consent prompts must say the guest runs “via TranslationLayer”, show
   guest-declared capabilities as *declared*, and never impersonate the
   guest app to any host security service (agent 14 §13, agent 17 §7).
4. **Session placement:** launch the broker in the console user's GUI
   domain (`gui/<uid>` / LaunchServices `open`), not as a root daemon.
   Same-uid SSH-launched brokers also connect on this OS (§2.1), but do
   not depend on that quirk for other-uid/FUS configurations — retest.
5. **Sandbox:** if the broker is App-Sandboxed, verify its profile
   allows `com.apple.windowserver.active` (+ render services) —
   reproduce-and-check with the §6 denial table if windows silently get
   number 0. A default App Sandbox profile is fine; a hand-tightened
   one is the risk.
6. **Never** `DYLD_INSERT` into WindowServer, never disable SIP/
   Gatekeeper, never strip quarantine to obtain a session — none is
   needed for the legitimate client path (§8.1).

---

## 10. Failure-mode dictionary (symptom → cause)

| Symptom | Cause (this OS) | Fix direction |
|---|---|---|
| `bootstrap_look_up` `kr=1102` | Wrong service string (case!) — `com.apple.WindowServer` ≠ `com.apple.windowserver` | Use exact lowercase names (§1, §3) |
| `bootstrap_look_up` `kr=1100` | Seatbelt/sandbox `mach-lookup` denial | Allow the name incl. `.active` (§6) |
| `SLSMainConnectionID() == 0`, `SLSNewConnection` `r=1000,cid=0` | `.active` (or prefix) lookup denied; or no usable session | §6 table; check session/uid (§2) |
| AppKit window number `0`, frame `{{-40,-200},…}`, no crash | Connection silently failed (cid 0) | Assert cid/windowNumber ≠ 0 after connect |
| SIGSEGV calling `SLSNewConnection(&cid)` (1-arg legacy prototype) | Modern signature is `(ignored, &cid)`; 2nd-arg register garbage dereferenced | `(0,&cid)` form, §5.2 — re-verify per OS |
| `dlsym("CGSConnectToWindowServer"/"CGSDefaultConnection") == NULL` | Symbols removed; old headers lie | Use `SLSMainConnectionID` / `*DefaultConnectionForThread` (§5.1) |
| Window titles `'?'`/absent in window list, `Preflight* == 0` | No Screen Recording grant for responsible process (e.g. SSH/sshd) | TCC grant for the *responsible* (broker/bundle) identity (§8.2) |
| Windows exist but Dock/Force Quit show binary basename, no icon | Non-bundle client attribution | Ship broker as signed bundle (§7, §9) |
| Lookup succeeds, windows never visible (daemon/other-uid/FUS) — *documented, untested here* | Audit-token session/uid mismatch server-side | Run broker in console `gui/<uid>` session (§2) |

---

## 11. Open / unverified (explicit)

- **Other-uid / root / Background-session / FUS behaviour** — not tested
  (no passwordless sudo on the test box). §2's model is documented Aqua
  behaviour + same-uid measurements, not a measurement for those cases.
- **Stock SIP and Apple Silicon hosts** — test box is Intel with custom
  SIP (§0). Unsigned-exec and library-validation conclusions differ on
  AS; re-verify unsigned/ad-hoc and HR-broker loading there.
- **`SLSNewConnection` first argument semantics** — empirically
  value-insensitive on 15.8.5 (including garbage pointers); the
  “ignored” reading vs. “validated then replaced” is indistinguishable
  from outside. Pass `0`, re-probe per release.
- **`.active` primacy** — inferred from Seatbelt denial experiments on
  one OS build (§6). Older/newer releases may try the legacy name first
  or fall back; a robust client allows/looks-up both.
- **Direct `SLSNewWindow`-family protocol** — export presence verified,
  full window/backing-store call sequences not exercised; AppKit-level
  creation was the measured path (§5.4).
- **Responsible-process identity in the GUI-shell TCC measurement** —
  inheritance demonstrated (GUI=1 vs SSH=0); the exact ancestor pid was
  not printed.

---

## Appendix: reproduction checklist

```sh
# lookup (unsigned, any same-uid GUI/SSH context)
clang -O0 -g -o /tmp/wsprobe/probe /tmp/wsprobe/probe.c -ldl
perl -e 'alarm 10; exec @ARGV' /tmp/wsprobe/probe com.apple.windowserver
#  -> kr=0 ;  com.apple.WindowServer / COM.APPLE.WINDOWSERVER -> kr=1102

# modern connection form (2nd arg is the out-cid; 1-arg form segfaults)
perl -e 'alarm 10; exec @ARGV' /tmp/wsprobe/probe5 0
#  -> r=0 cid=444403 ... SLSReleaseConnection r=0   (values vary)

# AppKit window from unsigned binary
perl -e 'alarm 10; exec @ARGV' /tmp/wsprobe/appkit_probe
#  -> window=... number=1270 visible=1

# Seatbelt denial of .active kills SLS (cid=0 / r=1000 / windowNumber=0)
perl -e 'alarm 10; exec @ARGV' sandbox-exec -f /tmp/wsprobe/d.active.sb \
    /tmp/wsprobe/probe3 1
```

Environment recap for reproduction: macOS 15.8.5 (24H350), x86_64,
uid 501, WindowServer pid 157 (`_windowserver`), SIP custom
(Filesystem Protections disabled — see §0 caveat), probes in
`/tmp/wsprobe/` with 10–15 s `alarm` watchdogs.
