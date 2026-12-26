# 14 — Code Signing, Library Validation, Entitlements, Notarization, SIP & Sandbox

Agent 14/20 · TranslationLayer design series
Scope: what macOS's signing/notarization/SIP stack does and does not do when we
load an (unsigned) arm64 Mach-O ourselves in our own x86_64 process — bypassing
kernel `execve` of the arm64 slice, `mmap`-ing the file as data, translating it,
and executing x86_64 code we generate in a JIT cache. Plus the security
consequences of deliberately running untrusted translated code.

## 0. Assumptions (stated once, used throughout)

1. The **host** is an x86_64 process we ship: Developer-ID signed, Hardened
   Runtime on, notarized. It is the only thing Gatekeeper/AMFI will ever
   evaluate as "the app".
2. The **guest** is an arm64 (possibly arm64e) Mach-O, executable or dylib,
   possibly inside a universal ("fat") binary or an `.app` bundle. It may be
   unsigned, ad-hoc signed, Developer-ID signed, or Mac App Store signed.
3. Guest arm64 bytes are **never executed natively**. We map them
   `PROT_READ` as data, parse/translate them in userspace, and execute only
   host-ISA (x86_64) code minted into anonymous JIT pages. (The variant where
   a future arm64 host on Apple Silicon executes guest arm64 directly is
   covered in §3.3 — it is materially worse for signing enforcement.)
4. "Our process" may mean one process in an MVP, but §11 recommends splitting
   UI / broker / per-guest worker. Several recommendations only fully work
   with that split; they are flagged.

## 1. TL;DR

- Bypassing `execve` of the arm slice bypasses **AMFI's exec-time validation
  of the guest, Gatekeeper's first-launch assessment of the guest, guest
  library validation, and guest entitlements** — because none of those are
  ever invoked for a file we `mmap(PROT_READ)` and parse ourselves. The
  kernel cannot tell a "guest Mach-O" from any other data file.
- It does **not** bypass anything for code that actually executes: every
  executable page that runs is *our* generated x86_64 code, governed by our
  host identity, our csflags (Hardened Runtime, JIT entitlement), our
  sandbox/TCC attribution, and W^X. On Apple Silicon, AMFI/PPL enforce this
  even harder (see §3).
- Therefore: **the guest's signature and entitlements carry zero kernel
  weight in our process.** They are, at best, identity/provenance metadata
  we verify ourselves (`SecStaticCode`, hash pinning) and feed into *our own*
  policy prompt. The guest runs with the host's privileges, identity, and
  entitlements — full stop. Running a guest is, by construction, arbitrary
  code execution with our process's authority. The design must start from
  that fact, not from "it's just a translated binary, probably fine".
- We must re-implement, in userspace, the parts of Gatekeeper we are
  sidestepping (quarantine check, identity display, explicit consent,
  malware-scan hook), and confine the guest with a per-guest worker process
  + Seatbelt/App Sandbox + a syscall/API broker (§11). If we do none of
  that, we have built a signed, notarized application whose documented
  feature is "execute any unsigned binary the user downloaded, including
  the ones Gatekeeper would have blocked" — a malware loader with good
  branding.
- SIP is almost entirely **not** in our path: it protects platform binaries
  and system locations, not `mmap` of user files in our own process. We
  neither need to touch it nor may ask users to disable it (§8).

## 2. Normal loading vs. our loading

| Step | Normal macOS (execve / dyld) | TranslationLayer (manual loader) |
|---|---|---|
| Arch selection | Kernel/dyld pick native slice of fat binary; arm64 slice on x86_64 host is ignored | We parse fat header ourselves and extract the arm64 slice — the slice the kernel would never run here |
| Signature check of guest | AMFI verifies CodeDirectory page hashes, CMS chain, requirements at exec; library validation at `dlopen` | **None by OS.** Only whatever we do via `SecStaticCode*` / `codesign` verification (§4) |
| Guest entitlements | Kernel derives csflags, sandbox profile, TCC grants from signed entitlement blob | Ignored by kernel. Treated as untrusted hints for our policy engine (§6) |
| Hardened Runtime of guest | If guest is HR-signed, dyld enforces its library validation / no unsigned loads | Not enforced; our translator decides what guest code may call |
| Gatekeeper/XProtect | `syspolicyd` assesses quarantined app at first launch; XProtect scan | Never consulted for a `PROT_READ` mmap (§7) |
| Guest sandbox | If guest is a sandboxed app, Seatbelt profile applied at its exec | Guest inherits **host's** sandbox/TCC identity — usually wrong in both directions |
| Executable pages | Signed file pages mapped RX by dyld after validation | Our unsigned JIT cache pages, allowed only via JIT entitlement/`MAP_JIT` (§3) |
| Debugger/task ports | `get-task-allow`, debugger entitlement, SIP rules | Host's flags govern; guest has no independent debug identity |

The pattern: every protection that is keyed to *the binary being loaded*
evaporates; every protection keyed to *the running process* applies to the
guest exactly as to our own code. Plan accordingly.

## 3. AMFI and executable-memory enforcement

### 3.1 The two hosts we care about

**(a) Intel Mac, native x86_64 host.** No hardware page-signature
enforcement. The kernel happily maps unsigned file pages executable;
enforcement lives at `execve`/`dlopen` time (AMFI + dyld + Gatekeeper).
A manual `mmap(PROT_EXEC)` of a file would mostly "work" — which is
precisely why we must not rely on the OS to stop us loading guest bytes,
and why our loader must map guest segments `PROT_READ` (data) only.

**(b) Apple Silicon Mac, x86_64 host under Rosetta 2.** The host process
is itself translated x86_64 code running on arm64 hardware. Executable
pages on Apple Silicon are enforced by AMFI/PPL: file-backed executable
pages must be covered by a valid signature, and W^X is hardware-enforced.
Anonymous executable memory is only available as JIT memory (`MAP_JIT`)
to a process entitled for it. Rosetta confers no blanket exemption on
our process: an HCS/JIT-using x86_64 app on AS still needs the JIT
entitlement and `MAP_JIT` discipline, and its generated code is the
Rosetta translator's cached pages plus ours. (Conversely, note: on AS we
could not take the "just run the arm64 bytes" shortcut even if we wanted
to from an x86_64 process — see §3.3.)

### 3.2 JIT pages: the only legal source of executable memory for us

Our translator is, to the kernel, a JIT compiler. Rules that follow:

- Use `mmap(..., PROT_READ|PROT_WRITE, MAP_ANON|MAP_PRIVATE|MAP_JIT, ...)`
  under the `allow-jit` entitlement (§5), flip to RX with `mprotect` /
  `vm_protect`, and toggle write access around emission with
  `pthread_jit_write_protect_np(0/1)` per thread (check current SDK —
  newer macOS adds callback-based variants; verify on the target OS).
  **Never RWX simultaneously** outside the transient `MAP_JIT` window the
  API sanctions, and prefer a single large `MAP_JIT` reservation carved
  into blocks over many small mappings (historically Apple documented a
  one-region expectation for `allow-jit`; don't depend on undocumented
  multiplicity either way — measure on each target OS).
- Without `allow-jit` (or `allow-unsigned-executable-memory`, or the
  nuclear `disable-executable-page-protection`), a Hardened-Runtime
  process that tries to make unsigned pages executable gets killed:
  `EXC_BAD_ACCESS (SIGKILL - Code Signature Invalid)` is the classic
  symptom, usually at first jump/`mprotect`, not at allocation.
- `allow-unsigned-executable-memory` is the broader alternative: it
  permits executable anonymous/file memory *without* `MAP_JIT` framing.
  It is strictly more powerful and strictly less auditable. Prefer
  `allow-jit` + `MAP_JIT`; reach for the broader entitlement only if a
  concrete allocation pattern (e.g. mirroring guest `vm_allocate` +
  protect semantics) demonstrably needs it, and document why in the
  signing checklist (§12).
- `disable-executable-page-protection` effectively switches off AMFI
  code-signing enforcement for the process. **Do not ship it.** Notarization
  may still pass with it, which makes it more dangerous, not less: it
  removes the seatbelt and passes inspection.

### 3.3 Variant: native arm64 execution on Apple Silicon (future-proofing note)

If a later agent proposes an arm64 host on Apple Silicon that executes
translated-through (i.e. original) arm64 guest code: unsigned or
ad-hoc guest slices mapped file-backed `PROT_EXEC` will be rejected by
AMFI, and even `MAP_JIT`-copying guest bytes is just JIT-generating
unsigned code that the JIT entitlement permits — i.e. we would be
deliberately using our JIT entitlement to materialise the guest's exact
bytes. That path needs the same Gatekeeper-equivalent policy (§7, §11)
*plus* an explicit decision that signature-agnostic JIT emission is
intended. Flag for the JIT agent; do not drift into it accidentally.

## 4. Code signing of the guest: what we can still verify

Losing kernel enforcement does not mean the guest signature is useless
data. It is valuable for **identity**, worthless as a **safety proof**.

### 4.1 What a guest signature actually is

Per-slice CodeDirectory (hashes of code pages, identifier, Team ID,
flags incl. Hardened Runtime / library-validation bits, requirements),
CMS signature chaining to Apple Root / Developer ID / Mac App Store
intermediates, and an embedded entitlements blob (XML plist, and DER
entitlements on newer OSes). In a fat binary each slice has its own.
Extracting the arm64 slice to a temp file severs it from the fat-level
signature context — verify *before* extraction, on the original file,
and independently hash the slice byte range ourselves.

### 4.2 Verification we should do (userspace, from the x86_64 host)

- `SecStaticCodeCreateWithPath` + `SecCodeCheckValidity` (Security
  framework) works fine on a Mach-O of another architecture — it parses
  and validates, it does not execute. Record: signing identifier, Team
  ID, authority chain (Apple-platform / Developer ID / ad-hoc / none),
  code-signing flags, entitlements dict via
  `SecCodeCopySigningInformation`. Treat every field as untrusted input
  until the chain validates.
- Independently compute SHA-256 over the exact slice bytes we will parse
  (from the same open fd, §11.4). **The hash — not the path, not the
  Team ID — is the identity** for consent records and cache keys. A
  valid signature over *different* bytes must not authorise *these* bytes.
- `spctl --assess` on the original bundle/file is a useful second opinion
  at policy time (it asks `syspolicyd` "would Gatekeeper accept this?"),
  but it is a CLI subprocess, heuristics vary for bare Mach-O files vs
  bundles, and it answers a question about the file — not about running
  it via translation. Use as input, never as the gate itself (§7).

### 4.3 What a valid guest signature does NOT give us

- It does not restore guest Hardened Runtime, library validation, or
  sandbox in our process. A notarized, sandboxed arm64 app translated
  into our unsandboxed worker is **less** confined than its author
  intended. Signature ⇒ "author's key, unchanged since signing" and
  "Apple scanned it once" (if notarized). Nothing about runtime safety,
  and nothing about the semantics our translator preserves or drops
  (PAC/BTI pointers, arm64e chained-fixup authentication bits, memory
  ordering, signals — translator agent's problem, but the security
  consequence lands here: signed ≠ safe *as translated*).
- Conversely, unsigned ≠ malicious (open-source, homebrew, user-built).
  Policy must be consent-based, not signature-binary (§7).

## 5. Library validation

Library validation (the `CS_RUNTIME_LIBRARY_VALIDATION` flavour of
Hardened Runtime) makes dyld refuse to load dylibs not signed by Apple,
by the same Team ID, or platform binaries.

- **For guest dylibs:** library validation is simply not in the picture.
  We never `dlopen` arm64 code (we couldn't on x86_64 anyway); we parse
  and translate it. If the translator agent implements guest `dlopen` by
  forwarding to host `dlopen` with a translated path, that forwarding
  policy *is* our library-validation replacement and must be an allowlist
  (§10, R6). Default: guest-initiated load of any host dylib by path is
  denied; only framework forwards we explicitly implement are allowed.
- **For the host:** if our own app legitimately loads unsigned/third-party
  plug-ins via dyld, it needs
  `com.apple.security.cs.disable-library-validation`. Prefer *not*
  granting it to the UI process; if a helper genuinely needs it, grant it
  to that helper binary only (§12), because the entitlement is
  per-binary and notarization reviewers read it as "loads arbitrary
  code" — which, for a translation layer, is true and must be scoped as
  narrowly as the binary structure allows.
- Watch the accident case: a universal guest binary placed where our code
  later `dlopen`s a *bundle* by path could silently load its x86_64 slice
  natively, bypassing the translator and all §11 mediation. Loader code
  must never `dlopen`/`NSBundle load` anything derived from guest paths.

## 6. Entitlements: host (real) vs. guest (fiction)

### 6.1 Guest entitlements are not enforced — full stop

The kernel converts a *validly signed* entitlement blob at exec into
csflags, a Seatbelt profile, and TCC-relevant identity. We skip exec, so
none of that happens. Guest entitlements like `app-sandbox`,
`network.client`, `files.user-selected.*`, `allow-jit`, camera/mic
usages, Mach-service names, or any `com.apple.private.*` are **claims by
the guest author**, parsed by us, with exactly the trust level of a
string in the binary. Rules:

- Never translate a guest entitlement into a kernel grant. There is no
  API to mint TCC consent, sandbox extensions, or csflags for another
  binary, and faking the *effect* (e.g. "guest asked for network, so the
  broker allows network") must be a conscious, logged policy decision
  (§11), defaulting to deny.
- Private/platform entitlements (`com.apple.private.*`, `platform-application`,
  `com.apple.developer.endpoint-security.client`, Rosetta/AMFI-adjacent
  privileges) cannot be acquired by us at all without Apple-granted
  provisioning. Guest code that needs them cannot be honoured; the
  translator/broker must fail the call closed, not improvise a pretend
  privilege.
- Showing guest entitlements in the consent prompt is good UX ("this
  guest claims network + documents access") — label them "declared",
  never "granted".

### 6.2 Host entitlements we need / must not have

| Entitlement | Verdict | Why |
|---|---|---|
| `com.apple.security.cs.allow-jit` | **Required** (worker/JIT binary) | Legal JIT memory under Hardened Runtime (§3.2) |
| `com.apple.security.cs.allow-unsigned-executable-memory` | Conditional | Only if `MAP_JIT` pattern demonstrably insufficient; broader power, document justification |
| `com.apple.security.cs.disable-library-validation` | Conditional, helper-only | Only if that binary truly dlopens unsigned host dylibs (§5) |
| `com.apple.security.app-sandbox` | **Recommended for UI; worker profile via helper design** | Confines host; but App Sandbox also confines the *guest* to the host's container — plan file/network access around it or exempt the worker by design (§9, §11) |
| `com.apple.security.cs.get-task-allow` | **Never in shipped builds** | Disables HR protections, enables task-port attach to the process; dev-only signing |
| `com.apple.security.cs.disable-executable-page-protection` | **Never** | Switches off AMFI enforcement for the process (§3.2) |
| `com.apple.security.cs.allow-dyld-environment-variables` | **Never** (unless proven need) | `DYLD_INSERT_LIBRARIES` into our own process = anyone who can set env owns us |
| `com.apple.security.cs.debugger` | Dev/debugger builds only | Task-port attach to other processes; not a runtime feature |

Minimal shipped host entitlements example (adjust per binary; see §12):

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <!-- JIT cache emission (worker binary primarily) -->
    <key>com.apple.security.cs.allow-jit</key>
    <true/>
    <!-- Only add if this binary really dlopens unsigned host libraries:
    <key>com.apple.security.cs.disable-library-validation</key>
    <true/>
    -->
    <!-- App Sandbox for the UI binary, if adopted:
    <key>com.apple.security.app-sandbox</key>
    <true/>
    <key>com.apple.security.network.client</key>
    <false/>  <!-- guest network is broker-mediated, not ambient -->
    -->
</dict>
</plist>
```

Note the asymmetry the security reviewer will (rightly) poke at: the
notarized host advertises "may JIT unsigned code" — that is the product.
The mitigation story (§11) is what makes that acceptable, and it must be
documented wherever the entitlement is requested (notarization is
automated, but Mac App Store review is not — see §7.3).

## 7. Notarization, Gatekeeper, XProtect, quarantine

### 7.1 Host notarization (non-negotiable)

Sign the host Developer-ID + Hardened Runtime (`--options runtime`,
RFC 3161 timestamp), submit with `notarytool`, staple the ticket.
Without it: first-launch Gatekeeper blocks/deters our own app, and users
who learn to bypass warnings for *us* will bypass them for anything.
With it: Gatekeeper is satisfied about the **host**. It says nothing
about guests fetched or loaded afterwards — Apple does not review
runtime-translated code, and we must not market notarization as
endorsement of guest behaviour.

Practical build notes:

- Sign inside-out, avoid `--deep` over any tree containing guest
  binaries/resources (it will happily ad-hoc/Developer-ID-sign a guest
  slice and make notarization scan treat it as our nested code).
- If guest binaries must ship inside the bundle (sample/demo guests),
  expect the notary scanner to analyse them as executable content:
  unsigned nested Mach-O is a common rejection/warning source. Cleaner:
  ship host only; guests arrive user-side (download/local path) through
  §7.2 policy. Shipping guests as inert data to dodge the scanner is
  evasion — don't; if a guest is bundled, it should survive codesign
  verification as its own identity (§4) and be labelled as such.
- Updates to the host itself must be signed; any auto-update channel
  (Sparkle etc.) needs its own signature verification (e.g. EdDSA)
  independent of TLS. An update channel is an RCE channel by design.

### 7.2 Guest Gatekeeper-equivalent ("GuestGate") — we must rebuild this

Kernel facts that shape the design:

- `com.apple.quarantine` xattr (`flags;epoch;agent;uuid`, e.g.
  `0083;…;Chrome;…`) is set by the downloading agent (browser, mail,
  Archive Utility propagating from a quarantined DMG/ZIP), and checked
  by `syspolicyd`/AMFI at **exec and at dyld library load** — library
  loads of *notarized/old-signed* code historically don't even prompt
  ("Library loads never require a first launch prompt"), and plain
  `mmap(PROT_READ)` of a quarantined file triggers **no** Gatekeeper
  evaluation at all. That last fact is the whole ballgame: our loader
  path is invisible to Gatekeeper by construction.
- Absence of quarantine proves nothing: `curl`/`wget`, `git clone`,
  AirDrop-adjacent flows, and files written by other tools often carry
  no quarantine flag. Presence is a strong "came from a browser, never
  vetted by a launch" signal; absence is neutral.
- `com.apple.provenance` and similar launch-associated xattrs are
  set/managed around real launches; don't treat their presence/absence
  on a guest file as a trust signal.
- Modern macOS (Sequoia+) removed the right-click "Open" bypass for
  unnotarized apps in favour of Privacy & Security settings. Our
  GuestGate prompt is the equivalent control for guests and should be
  at least as deliberate: no one-click "always allow this folder".

GuestGate policy (minimum):

1. Before parsing beyond the fat header: read quarantine xattr from the
   opened fd/path (`listxattr`/`getxattr`, record agent + uuid).
2. Verify identity per §4.2; compute slice SHA-256.
3. Decision inputs: quarantined?, signature status (platform /
   Developer-ID+notarized-known / ad-hoc / unsigned), Team ID,
   declared guest entitlements (§6.1), requested capabilities (network,
   file write — from broker policy, §11).
4. Default: **quarantined + (unsigned or ad-hoc)** ⇒ block until explicit
   per-hash user consent, showing filename, hash fingerprint, source
   agent if known, and "this code has not been checked by Apple
   Gatekeeper and will run with TranslationLayer's privileges" (or the
   worker's, §11 — still say plainly it is untrusted code execution).
   Consent is stored keyed by SHA-256 (+ Team ID when signed), never by
   path alone, never scoped to a directory.
5. Signed/notarized guests still get a first-run notice (identity
   display), because §4.3: signature ≠ translated-runtime safety.
6. Log every decision (timestamp, hash, xattr state, who consented) to
   the unified log / a local audit file outside guest reach.
7. Never silently strip quarantine xattr to make the prompt go away.
   (`xattr -d` by the *user* is their prerogative; our code removing it
   as a side effect of loading would be actively destroying evidence
   and is a red line, §13.)

### 7.3 App Store reality check

A downloaded-executable-code / JIT-translation product is a poor Mac App
Store fit (App Sandbox mandate, rules against downloading executable
code, private-entitlement temptations for VM-class features). Target
**Developer ID + notarization, outside the MAS**, and treat any future
MAS ambition as a separate product negotiation with Apple, not a
checkbox. (Not legal advice; flag for product/legal review.)

## 8. SIP implications

System Integrity Protection (plus its siblings: AMFI, sealed system
volume, Endpoint Security entitlements) protects `/System`, platform
binaries, and kernel policy. For us:

- **Not in our path.** SIP does not inspect `mmap` of user files, does
  not evaluate guest signatures, does not restrict a user process
  reading/translating another file. Our by-hand loader needs no SIP
  change, and gets no SIP assistance.
- **Boundary we must respect:** we cannot inject into, `DYLD_INSERT`
  into, task-attach to, or patch platform/signed system processes
  (Finder, Safari, `syspolicyd`, `amfid`) to borrow their privileges —
  SIP + their library validation + task-port restrictions block this,
  correctly. All guest execution stays in processes we own.
- **Red lines:** never instruct users to `csrutil disable`, never
  `spctl --master-disable`, never ship a helper whose job is to weaken
  Gatekeeper/SIP for guest files, never load kernel extensions /
  System Extensions for translation (none needed; ES client entitlement
  requires Apple approval and is out of scope). If a future feature
  seems to require weakening a platform protection, that is a design
  smell to escalate, not a setup step.
- SIP *does* indirectly shape debugging: attaching a debugger to our
  own Hardened-Runtime process requires `get-task-allow` (dev builds)
  or the debugger entitlement; plan dev signing identities separate
  from release (§12). It does not restrict debugging our own
  non-platform process in dev.

## 9. Sandbox, TCC, and identity confusion

This is the most under-appreciated section. When guest code runs in our
process, **the OS attributes everything the guest does to us**:

- **Seatbelt/App Sandbox:** the profile applied at *host* exec governs
  the whole process tree we spawn. A sandboxed guest app runs with a
  sandboxed host's container (frustrating, possibly breaking its
  expected file paths); an unsandboxed host gives a guest that expected
  its own sandbox a completely open filesystem. There is no per-guest
  kernel profile available mid-process. Seatbelt can be applied once,
  irreversibly, per process — hence per-guest worker processes are the
  only clean granularity (§11). Note `sandbox_init`/`sandbox-exec`
  Seatbelt APIs are long-deprecated by Apple: still functional, but
  unsupported and version-fragile — if used for workers, pin profiles,
  test per OS release, and prefer App-Sandbox-signed helpers/XPC where
  the capability model fits. `sandbox_extension_*` file tokens can grant
  the worker/app access to specific user-selected files without
  broad entitlements.
- **TCC:** Camera, Microphone, Accessibility, Input Monitoring, Screen
  Recording, Full Disk Access, Local Network, Contacts, etc. are
  granted (or prompted) against the *responsible process* — our host
  binary, its bundle ID and signing identity. Guest code calling
  `AVFoundation`, posting CGEvents, or reading the TCC-protected file
  presents *our* prompt with *our* name. Requesting broad TCC for the
  host therefore silently arms every future guest. Policy: request the
  minimum TCC the UI itself needs; gate guest-reachable TCC APIs behind
  the broker with explicit per-guest consent; warn in the prompt copy
  (§7.2) that approved guests inherit whatever the user granted us.
- **Keychain / credentials:** code in-process can call `SecItem*` and
  read any item our signing identity's access group can read, plus
  tokens/cookies/env the host legitimately holds. This alone forbids
  running guests in the UI process (§11). Workers get their own
  keychain access group (per-worker-binary identity) and no host secrets.
- **Network attribution:** connections egress under host identity
  (firewall/proxy/VPN-per-app attribution confusion) and host entitlements
  (`network.client` sandbox entitlement is host's). Broker-mediated,
  default-deny network is the mitigation; ambient host network access
  for guests is not acceptable.
- **`responsible_pid` inheritance:** child processes inherit TCC
  responsibility up the tree. Broker/worker spawning must be deliberate
  about which process asks for what, or prompts will name the wrong app.

## 10. Security risks of running untrusted translated code

Catalogue, roughly in severity order. "Guest" = any translated Mach-O we
agree to run, malicious or merely buggy.

- **R1 — Arbitrary code execution by design (Critical).** The feature is
  running attacker-controlled code with host UID/privileges. A malicious
  guest is native-malware-equivalent: file theft/ransom, persistence
  (LaunchAgents, login items, cron-equivalents), credential/Keychain
  theft (§9), browser-token/cookie theft, C2, LAN scanning. Translation
  does not sanitise syscalls unless the mediation layer does (§11.3).
  Signature/Gatekeeper/XProtect bypass is inherent to the loading path
  (§2) — the *only* compensating controls are GuestGate consent (§7.2)
  and confinement (§11). A "safe/neutered guest" mode does not exist by
  default; don't imply one.
- **R2 — Translator/loader memory corruption (Critical).** Our Mach-O
  parser, relocation/chained-fixup resolver, lazy-bind interpreter, and
  arm64→x86_64 code generator consume fully attacker-controlled input
  (load commands, `LC_DYLD_INFO` opcodes, fixup chains, export tries,
  segment overlaps, gigantic `filesize`/`vmsize`, misaligned vmaddrs).
  A bug here is RCE in the *worker/host*, potentially escaping the
  mediation the guest itself was supposed to be confined by — i.e. the
  component that is supposed to be the security boundary is the most
  exposed parser in the system. Memory-safe implementation language for
  parsing, strict bounds/overflow checks on every offset (file + VM),
  reject overlapping/aliased segments, fuzz the parser and fixup
  engine with crafted Mach-O corpora, resource limits on all sizes.
- **R3 — Syscall/ABI confusion (Critical).** Guest syscalls (BSD numbers,
  mach traps) and library calls arrive with guest-space pointers and
  lengths. Forwarding a raw syscall number or pointer to the host
  kernel/dyld without semantic translation is a confused-deputy: wrong
  syscall, host-buffer overread, double-fetch races (guest threads
  mutating a path/length buffer between validation and use — copy-in
  once, validate the copy). The syscall/pointer mediation table is TCB;
  allowlist it, default-deny `execve`, `fork`-bomb-enabling calls,
  `ptrace`, `kextload`-adjacent and mach-port-rights-escalating traps
  unless a specific guest feature needs them (§11.3).
- **R4 — JIT-cache poisoning / W^X holes (High).** If guest code can
  write the translation cache (shared cache dir, RWX windows held too
  long, cache files writable by guest-reachable paths), it can execute
  arbitrary host x86_64 directly, skipping translation checks entirely.
  Cache on disk: per-user `0700` dir, filename/key = guest SHA-256 +
  translator version, verify hash/version on reuse (or just regenerate
  in memory — safest, slower), never `MAP_SHARED` writable executable.
  In memory: strict RW↔RX flipping (§3.2), guard pages around cache
  blocks, no writable+executable guest segment ever maps RWX.
- **R5 — Parser TOCTOU & filesystem tricks (High).** Verify-then-reopen
  by path lets an attacker swap the file between GuestGate hashing and
  parsing (symlink swaps, guest bundle self-modification). Open once
  (`O_NOFOLLOW` where apt), hash + xattr-check + `mmap` from the same fd,
  re-`fstat` (dev/ino/size/mtime) after hashing. Guest `.app` resource
  and `@rpath` resolution must canonicalise inside the guest bundle
  root and reject `..`/symlink escape (§5, loader agent).
- **R6 — Host-API bridging privilege escalation (High).** Translated
  guest calls into host frameworks (Foundation, AppKit, Security,
  Network, `dlopen`, `posix_spawn`) execute with host authority. Every
  forwarded API is a capability we chose to grant (§9). Classic traps:
  guest `dlopen` by attacker path, `NSTask`/spawn to `/bin/sh` (native
  x86_64, unmediated), `SecItem*` (R1), Accessibility event posting,
  `FileManager` writes to `~/Library/LaunchAgents`. Broker with
  allowlist; spawn/exec default-deny in the worker's Seatbelt profile.
- **R7 — Entitlement/TCC impersonation (High).** Guest inherits host TCC
  grants and prompts (§9); a guest that triggers a camera/mic prompt
  gets it granted to *our* notarized name, and future guests free-ride.
  Also: guest-declared entitlements displayed as if granted (§6.1) would
  mislead users — copy must say "declared".
- **R8 — Resource exhaustion / DoS (Medium).** Self-modifying or
  recursive guest code exploding the translator, pathological fixup
  chains, fork/memory bombs, infinite translation loops, huge Mach-O.
  Mitigate with rlimits (`RLIMIT_AS/CPU/NPROC/NOFile`), worker kill
  switch, translator instruction/block budgets, file-size ceilings.
- **R9 — Signal/fault & undefined-behaviour mismatches (Medium).**
  Guest `SIGSEGV` on `__PAGEZERO` (we cannot reserve the guest's null
  page in the host; a guest null-deref must fault as guest-visible
  signal, never corrupt host mappings), `SIGILL`/`SIGTRAP` translation,
  arm64 memory-ordering/atomics vs x86 TSO, unaligned accesses, PAC-
  authenticated pointers fed to the translator. Bugs here are crashes
  at best, exploitable state confusion at worst — faulted guest PCs
  must never be misattributed to host code by the crash handler.
- **R10 — Persistence & self-modification (Medium).** Guest-writable
  Mach-O/bundle or cache makes run *n+1* different from what was
  consented in run *n*. Consent is per-hash (§7.2); a changed hash
  re-prompts. Worker filesystem access default read-only for the guest
  bundle; writes go to a per-run scratch dir, discarded or quarantined
  for inspection.
- **R11 — Supply-chain / download channel (Medium).** Guests fetched over
  the network at runtime: TLS + hash pinning, no silent guest updates
  (an update is new untrusted code ⇒ new GuestGate decision), host
  update channel signed (§7.1).
- **R12 — Side channels & co-residency (Low, note-only).** Translated
  code shares caches/cores with host secrets; speculative/architectural
  side channels are out of scope for v1 but argue for the §11 process
  split (no host secrets in worker address space).

## 11. Mitigations: recommended architecture

### 11.1 Process separation (the load-bearing decision)

```
User
  │
  ▼
┌─────────────────────────────┐   XPC (audit-token checked)   ┌──────────────────────────────┐
│ UI host                     │ ────────────────────────────▶ │ Broker (no guest code ever)  │
│ Developer-ID, notarized,    │                               │ - GuestGate consent records  │
│ Hardened Runtime, NO JIT,   │ ◀──────────────────────────── │ - file/network mediation     │
│ NO guest secrets, min TCC   │   decisions, mediated results │ - keychain (own group only)  │
└─────────────────────────────┘                               └──────────────┬───────────────┘
                                                                           │ XPC, allowlisted ops only
                                                                           ▼
                                                        ┌──────────────────────────────┐
                                                        │ Per-guest Worker (disposable)│
                                                        │ - allow-jit, MAP_JIT cache   │
                                                        │ - Seatbelt/AppSandbox profile│
                                                        │   (this guest only)          │
                                                        │ - rlimits, scrubbed env      │
                                                        │ - translated guest runs HERE │
                                                        │   and nowhere else           │
                                                        └──────────────────────────────┘
```

- UI never parses guest Mach-O (R2 parser bugs land in a worker, where
  they buy an attacker only what the guest already has — see caveat in
  §11.2) and never executes translated code.
- Broker owns consent DB, mediation policy, and any capability that
  reaches outside the worker (files beyond the guest bundle, network,
  TCC-gated APIs). Worker→broker is the syscall/API mediation path
  (R3/R6); its latency is the price of the boundary. (An in-process
  translator that issues real syscalls directly has no equivalent
  boundary — acceptable only behind an explicit "trusted local binary,
  I built it myself" dev mode, §11.5.)
- One worker per guest run; kill-and-discard on exit/fault. Seatbelt
  profile is per-process and irreversible, which is exactly why
  per-guest matters (§9).

### 11.2 Honest caveat on parser placement

If the parser/translator/codegen run *inside* the worker, a parser bug
(R2) compromises the worker — same trust level as the guest itself, so
acceptable *provided* the worker cannot reach broker/UI privileges
except through the mediated channels, which must themselves validate
everything (broker treats worker messages as guest-controlled input).
If parser-in-worker is unacceptable for a given deployment, split a
fourth, memory-safe **parser process** whose output is a validated IR
handed to the worker — more IPC, cleaner story. Decide with the
loader/translator agents; either way, memory-safe language + fuzzing
are required, not optional.

### 11.3 Mediation defaults (initial policy)

- Files: read-only access to the consented guest bundle (by fd/token,
  §11.4); writes only to per-run scratch; no home-directory ambient
  access; no `LaunchAgents`/login-item persistence paths.
- Network: default deny. Per-guest, per-prompt allow only, broker-owned.
- Process: no `execve`/`posix_spawn` of host binaries from guest code;
  fork only inside worker under rlimits, or deny v1.
- Mach IPC: only the broker port; deny `mach-lookup` of host services.
- Environment: scrub `DYLD_*` and host secrets from worker env; pass an
  allowlisted guest env.
- Signals/debug: guest cannot `ptrace` host/broker tasks (Seatbelt +
  task-port policy); worker crash ⇒ worker death, UI unaffected.

### 11.4 Loading hygiene (binds §4/§7.2 together)

Open guest file once → `fstat` → xattr (quarantine) read → SHA-256
(slice) → `SecStaticCode` verification → GuestGate decision → `mmap`
`PROT_READ` from the same fd → parse from the mapping → re-`fstat`
compare. Hold the fd for the run. Cache translations keyed by that
SHA-256 (§10 R4).

### 11.5 Progressive trust tiers (product shape)

1. **Tier 0 — analyze only:** parse/report identity, segments, imports,
   declared entitlements; never execute. Default for quarantined/unknown.
2. **Tier 1 — run confined:** §11.1 worker + default-deny mediation.
   Requires GuestGate consent (§7.2).
3. **Tier 2 — run trusted (dev):** user-bundled/self-built binary,
   explicit opt-in, may relax mediation (still per-hash consent, still
   logged). Never the default, never reachable from a downloaded file
   without passing Tier 1 prompts.

## 12. Host build & signing checklist

```sh
# Inside-out signing (order matters); sign each binary with exactly the
# entitlements it needs - no --deep over guest content.
codesign --force --options runtime --timestamp \
  --sign "Developer ID Application: Example (TEAMID)" \
  --entitlements Worker.entitlements      TranslationLayerWorker
codesign --force --options runtime --timestamp \
  --sign "Developer ID Application: Example (TEAMID)" \
  --entitlements UI.entitlements          TranslationLayer.app

codesign --verify --strict --verbose=4    TranslationLayer.app
spctl --assess --type execute -vv         TranslationLayer.app   # Gatekeeper view

xcrun notarytool submit TranslationLayer.zip --keychain-profile "AC" --wait
xcrun stapler staple TranslationLayer.app
xcrun stapler validate TranslationLayer.app
```

Checklist:

- [ ] Each binary: minimal entitlements from §6.2 table; JIT only where JIT lives.
- [ ] Release signing identity ≠ dev identity; dev builds may use
      `get-task-allow` + ad-hoc, release builds must not.
- [ ] Hardened Runtime on for every shipped binary (`codesign -dv` shows
      `flags=…runtime`); verify no binary silently lost it in the chain.
- [ ] Notarize + staple; confirm `spctl` accepts offline (stapled ticket).
- [ ] No guest Mach-O inside the app tree at signing time (§7.1), or if a
      demo guest ships, it is signed/verified as its own identity and
      passes through GuestGate like any other guest.
- [ ] `DYLD_*` scrubbing in worker spawn; UI refuses to run with
      `DYLD_INSERT_LIBRARIES` set under HR (OS already blocks for HR
      processes without the entitlement — keep it that way).
- [ ] Unified-log audit trail (GuestGate decisions, mediation denials)
      is wired before first external test build.

## 13. Red lines (never, in any tier)

1. Never ask users to disable SIP/Gatekeeper, remove quarantine xattrs
   programmatically, or run our loader under `sudo`/root.
2. Never ship `get-task-allow`, `disable-executable-page-protection`, or
   `allow-dyld-environment-variables` in release binaries.
3. Never execute translated guest code in the UI process, and never
   parse untrusted Mach-O in the UI process (§11.1).
4. Never treat guest signature/entitlements as kernel-equivalent grants
   (§4.3, §6.1), and never present declared entitlements as granted.
5. Never `dlopen` a path derived from guest input (§5), and never
   forward guest `exec`/`spawn`/`dlopen` to ambient host equivalents.
6. Never use RWX mappings outside the sanctioned transient `MAP_JIT`
   write window; never `MAP_SHARED` writable executable cache.
7. Never let consent attach to a path/folder instead of a content hash
   (§7.2), and never silently re-consent a changed binary.
8. Never embed the update/download path for guests without hash-pinned,
   consent-gated updates (R11).

## 14. Decisions & open questions for other agents

- **Loader agent:** fat-slice extraction + `SecStaticCode` verification
  point (§4.1); fd-bound loading hygiene (§11.4); `__PAGEZERO` and
  segment-overlap rejection rules (R2/R9).
- **Translator/JIT agent:** `MAP_JIT` reservation strategy and
  write-protect toggling on each target OS (§3.2); in-memory-only vs
  on-disk cache decision (R4); fault/signal attribution (R9).
- **Syscall/API agent:** mediation allowlist contents (§11.3) — this
  document sets defaults (deny exec/spawn/network/ambient files), the
  agent owns the table. Pointer copy-in semantics (R3) are joint.
- **Product/legal:** MAS vs Developer-ID-only (§7.3); consent-prompt copy
  accuracy (§7.2, §9); whether Tier 2 (§11.5) ships in v1 at all.
- **Platform:** minimum macOS version (multi-region `MAP_JIT`
  expectations, DER entitlements, Sequoia Gatekeeper behaviour) — pin
  and test per release; Seatbelt deprecation risk (§9) needs an owner
  watching each OS beta.

## References (Apple documentation titles; consult current SDK/docs)

- "Hardened Runtime" · "Library Validation" · entitlements:
  `allow-jit`, `allow-unsigned-executable-memory`,
  `disable-library-validation`, `disable-executable-page-protection`,
  `get-task-allow`, `allow-dyld-environment-variables`.
- "Notarizing macOS software before distribution" (`notarytool`/`stapler`).
- "Enable the JIT Entitlements for the Hardened Runtime" / "Porting
  just-in-time compilers to Apple silicon" (`MAP_JIT`,
  `pthread_jit_write_protect_np`).
- "Inside Code Signing" (CodeDirectory, requirements, CMS, entitlements
  blobs/DER); Security framework `SecStaticCode`/`SecCodeCheckValidity`.
- "Gatekeeper" / `syspolicyd` assessment, `spctl --assess`; XProtect.
- "System Integrity Protection"; "App Sandbox" configuration;
  quarantine xattr (`com.apple.quarantine`) handling in
  LaunchServices/`syspolicyd` behaviour notes.
