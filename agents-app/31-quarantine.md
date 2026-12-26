# 31 — Quarantine: `com.apple.quarantine` on Downloaded `.app`s

Agent 31/50 · TranslationLayer `agents-app` series
Scope: the `com.apple.quarantine` extended attribute that browsers, mail,
and Archive Utility stamp on downloaded files — especially `.app` bundles —
what Gatekeeper normally does with it at first launch, why manual loading
in `tl` bypasses all of that, and the exact `tl` behaviour: **refuse
execution by default, require an explicit per-run flag, never strip the
attribute, never refuse mere inspection.**

Complements (does not restate): Agent 13 (CLI shape, exit codes, option
placement), Agent 14 §7.2/§11.4 (the GUI-host "GuestGate" design this CLI
rule is the command-line instance of). Where this doc and Agent 14 differ
in emphasis, the difference is deliberate: Agent 14 designs a consent
dialog for a future GUI host; this doc specifies the v1 CLI, which has no
dialog to offer.

## 0. TL;DR — the decision

| Situation | `tl run <guest>` | `tl info` / inspect |
|---|---|---|
| `com.apple.quarantine` present on the guest (bundle root, main executable, or both) | **Refuse before any guest code runs**; exit 126; tell the user the one flag that overrides | Run normally, print the quarantine fields, exit 0 |
| Present **and** `--allow-quarantined` given before the binary | Run, with a one-line warning on stderr naming the downloading agent | n/a (flag is a `run`-mode option; harmless if accepted elsewhere) |
| Xattr absent (`ENODATA`) | Run silently (same as a locally built binary today) | Print `quarantine: absent`, exit 0 |
| Xattr unreadable for a reason other than absence (I/O error, permission, malformed/empty value) | **Treat as present** (fail closed), same refusal path | Print `quarantine: unknown`, exit 0 |

Three rules are load-bearing and not negotiable in any mode:

1. **Warn-only is rejected.** A warning that scrolls past in a script, or
   goes to a detached stderr when the guest was launched from Finder/`open`,
   is no control at all (§4.4). Refusal is the control; the warning
   accompanies the explicit override.
2. **`tl` never removes or rewrites `com.apple.quarantine`** — not on
   refusal, not after a successful flagged run, not as a "helpful" cleanup
   (§4.2). Clearing it is the user's prerogative, done outside `tl`.
3. **Presence, not content, decides.** The agent name in the value is
   display-only provenance. Anyone who can write the file's xattrs can
   forge or delete the whole attribute, so quarantine is a *consent
   trigger*, not a kernel-style security boundary (§2.3).

## 1. What `com.apple.quarantine` is

### 1.1 Format

A single extended attribute (xattr) on the file or directory, set by the
*downloading agent*, not by the file's author:

```
0083;65f3a1c0;Safari;3F2504E0-4F89-41D3-9A0C-0305E82C3301
└─┬─┘ └──┬──┘ └──┬──┘ └──────────────┬───────────────┘
flags  epoch    agent               UUID
```

- **flags** — four hex digits. The bit layout is undocumented and has
  varied across releases; `tl` must not branch on individual bits. Parse
  the field, display it verbatim, decide on presence alone.
- **epoch** — download time (seconds since epoch, hex/decimal per
  vintage). Display-only.
- **agent** — the program that fetched or created the file: `Safari`,
  `Chrome`, `Firefox`, `Mail`, `Messages`, `Archive Utility`, … Display
  only (§3.5 sanitises it before printing).
- **UUID** — per-download identifier. Display-only; useful in bug
  reports so a user can quote exactly what `xattr -l` shows.

Inspect it as a user would:

```sh
xattr -l DownloadedApp.app
xattr -px com.apple.quarantine DownloadedApp.app
```

### 1.2 Who sets it, who propagates it, who doesn't

Set on download/creation by quarantining agents: web browsers, Mail and
Messages attachments, and Archive Utility when extracting an archive that
carried it. Propagated by xattr-preserving copies: Finder copying an app
out of a quarantined DMG, Archive Utility extraction of a quarantined
ZIP. **Not set** by `curl`/`wget`, `git clone`, package managers that
don't opt in, compilers/linkers producing a local build, or `unzip`
invoked from the CLI.

Consequences `tl` must internalise:

- **Presence** = "this arrived through a channel that marks unvetted
  downloads, and (normally) it has never been through a Gatekeeper first
  launch." Strong signal.
- **Absence** = *nothing*. It covers "I built this myself five minutes
  ago" and "I fetched it with `curl` and it is exactly as unvetted as the
  Safari download". Absence must never be reported to the user as
  "safe", "vetted", or "approved" — Agent 14 §7.2 makes the same point.
  The run-proceeds-silently rule for absent xattrs (§0) is a workflow
  decision for locally built guests, accepted residual risk, not a
  trust claim.

### 1.3 Where it can live on a `.app`

On a downloaded bundle the attribute may be present on the bundle
directory itself, on `Contents/MacOS/<CFBundleExecutable>`, on nested
helpers/frameworks, or several of these — which subset you get depends on
how the download and extraction were done, and it is not stable enough to
code against. `tl` therefore checks, for a bundle guest:

1. the `.app` bundle root directory,
2. its main executable (`Contents/MacOS/<name>` from `Info.plist`),
3. if the user passed the executable inside the bundle directly
   (`tl run Foo.app/Contents/MacOS/Foo`), the enclosing `.app` root
   derived from the path, in addition to the file itself — derivation is
   a path-string operation, the reads still happen on opened fds
   (§3.3), and a bundle root that contains no parseable `Info.plist` is
   simply not a bundle guest (Agent 17's loud-reject path governs).

For a bare Mach-O guest there is exactly one place to look: the file.
Quarantined = present on **any** checked location. (Checking every
nested helper's xattrs is out of scope for v1: helpers are future GUI
work, and a helper's own first *native* launch is its own Gatekeeper
event. Flagged as an open question in §6.)

## 2. Gatekeeper first-launch semantics — what we bypass

### 2.1 The normal path (native launch via LaunchServices/`execve`)

1. The user launches the quarantined app (Finder, `open`, Dock). The
   kernel/`execve` path consults `syspolicyd` because the xattr says
   "downloaded, never assessed".
2. Gatekeeper assesses the file: code signature chain and Team ID,
   notarization ticket (online check or stapled), whether the developer
   ID is known, and XProtect's known-malware signatures. Verdicts range
   from silent allow (well-known signed/notarized) through a warning
   dialog to a hard block (known malware, revoked identity).
3. For an unknown/unsigned developer the historical bypass was
   right-click → Open. **Since macOS 15 (Sequoia) that shortcut is gone**
   for unnotarized apps: the user must open Privacy & Security settings
   and choose "Open Anyway" there — a deliberately frictionful,
   settings-level consent. Anything `tl` builds must be at least as
   deliberate as that (§4.1 is).
4. On an accepted launch the system records the acceptance (provenance
   xattrs are written around launches; the quarantine flag is cleared/
   updated), so the gauntlet runs once, not every launch.
5. Independently, AMFI validates the signature at `exec`/load time and
   derives entitlements/sandbox/csflags — before a single guest
   instruction runs (Agent 14 §2).

Note the shape: assessment is keyed to the xattr, consent is recorded
per-file-identity, and the whole thing is triggered by *execution* of
that file.

### 2.2 The `tl` path (manual loading)

`tl` never `execve`s the guest. It `open`s the file, `mmap`s it
`PROT_READ` as data, parses the Mach-O, and interprets/translates the
arm64 slice in its own x86_64 process. Every step of §2.1 therefore
does not happen:

| Gatekeeper/AMFI step | Normal launch | Under `tl` |
|---|---|---|
| `syspolicyd` assessment triggered by quarantine | Yes, at first launch | **Never consulted** — reading/mapping a file as data triggers no evaluation at all |
| Notarization/signature verdict shown to user | Yes | Nothing; `tl` does not ask (optional `spctl` second opinion is Agent 14 §4.2, never the gate) |
| XProtect known-malware scan | Yes | **Bypassed** — no component of our loader path is scanned |
| "Open Anyway" consent friction | Yes (Settings-level since macOS 15) | **Bypassed** unless `tl` re-creates it (§4) |
| Quarantine cleared after acceptance | Yes, by the system | Stays set forever — we never trigger the clearing, and §4.2 forbids us clearing it ourselves |
| AMFI signature validation of guest, guest entitlements/sandbox | Yes, kernel-enforced | None; guest runs with `tl`'s identity, entitlements, TCC grants (Agent 14 §2/§6/§9) |
| Architecture gate | Kernel refuses arm64-only slice on Intel | We *select* that slice from the fat header — the slice the kernel would never run here, so no native assessment of it could have occurred on this machine anyway |

The last row deserves emphasis for `.app`s: on the Intel host `tl`
targets, a universal app's arm64 slice has *never* been natively
launchable, so there is no "it passed Gatekeeper when I ran it" state to
inherit. The quarantine xattr is the only first-launch signal that
exists for this slice, and §2.1's machinery is exactly what manual
loading walks around. **If `tl` does not check the xattr itself, then
for translated guests Gatekeeper effectively does not exist.** That is
the entire justification for §4, and it is also why "signed/notarized,
so let it through" is wrong: notarization assesses the bundle for
*native* launch; it says nothing about running its arm64 slice under
translation with our privileges (Agent 14 §4.3), and on this host the
native assessment may never have happened at all.

### 2.3 What quarantine is not

- **Not a security boundary against a local attacker.** Anyone who can
  write the bundle can `xattr -d com.apple.quarantine` it. The attribute
  protects the *downloader* from accidentally running unvetted code
  through the normal launch path; it does not withstand a hostile local
  writer. `tl`'s check inherits this limit: its job is to not silently
  become the launch path that walks around the warning, not to defeat
  an attacker who already has write access to the guest.
- **Not a malware verdict.** Presence does not mean malicious (most
  legitimately distributed apps are quarantined on arrival), and
  absence does not mean clean (§1.2). `tl`'s refusal message must say
  "not assessed", never "dangerous" (§4.3 copy).
- **Not interchangeable with `com.apple.provenance`** or other
  launch-associated xattrs (Agent 14 §7.2). `tl` reads exactly one
  attribute for this policy and ignores the rest.

## 3. Detection spec

### 3.1 API and error discrimination

Use `getxattr`/`fgetxattr` (`<sys/xattr.h>`) on the opened guest —
size-probe then read, retrying on `ERANGE` — and classify:

| Result | Classification |
|---|---|
| Value returned (any length ≥ 0, including empty) | `present` (parse fields leniently; unparseable still counts) |
| `ENODATA` (no such xattr) | `absent` |
| Any other error (`EACCES`, `EIO`, `ENOTSUP`, …) | `unknown` → fail closed for `run` (§0) |

`ENOTSUP` deserves its one sentence: on a filesystem that cannot store
xattrs at all (some network shares, FAT media) quarantine *cannot* be
represented, so "absent" would be a lie by construction; `unknown` +
the `--allow-quarantined` escape hatch is the honest behaviour, and
`tl info` shows the user which world they're in.

### 3.2 When the check runs

- `run` mode: after `open`/`fstat` of the guest, **before** segment
  mapping and before any guest instruction executes. (Parsing the fat
  header to find the slice is unavoidable to locate the executable in a
  bundle; full load-command parsing can wait until after the decision —
  Agent 14 §11.4's open-once → xattr → hash → verify → map order.)
- `info`/`imports` mode: alongside the existing parse, for display
  only. These modes never execute guest code, so quarantine never gates
  them; an `info` run on a quarantined app is exactly how a cautious
  user inspects a download before deciding anything.

### 3.3 TOCTOU discipline

Bind the check to the file actually loaded (Agent 14 §10 R5, §11.4):
open each checked location once, `fgetxattr` on that fd, `fstat` it,
and map/parse from the same fd. Do not check by path and then reopen by
path — between the two, a swapped bundle (symlink retarget, guest
self-modification from a previous run) would make the consent apply to
different bytes than the check saw. For the bundle-root check the fd
is an `O_RDONLY` directory fd; `fgetxattr` works on it. The derived
bundle root in §1.3(3) is opened the same way; if it cannot be opened,
that is `unknown` for that location, not silently skipped — unless the
path plainly contains no `.app` component, in which case there is no
bundle root to check.

### 3.4 What gets printed

`tl-info` gains, in Agent 13's `key: value` format, after `file:`:

```
quarantine: present | absent | unknown
quarantine-agent: Safari            (present only, sanitised §3.5)
quarantine-flags: 0083              (present only)
```

Omit the sub-fields when not present (Agent 13's "omitting unknown
fields" rule). No other output changes; stdout purity (Agent 13 §6)
means these lines are `info`-mode stdout like every other info field,
and never appear on `run`-mode stdout.

### 3.5 Sanitising attacker-controlled display strings

The xattr value is fully attacker-controllable (anyone can write it).
Before printing the agent/flags fields: cap length, replace anything
outside printable ASCII with `?`, so a crafted value cannot inject
newlines that forge extra `tl-run:`/`tl-info:` log lines or terminal
escapes into a user's terminal. This is cheap and mandatory; the fields
are provenance theatre, never parsed for decisions.

## 4. `tl` behaviour (normative)

### 4.1 The flag: `--allow-quarantined`

- Accepted **only before the binary path** in `run` mode, per Agent 13's
  rule that options live before `<arm64-binary>`. After the binary it is
  a guest argument and must not enable anything (§5 test 10 exists
  because this is the easiest way to get it wrong).
- **Per-invocation only.** No persistence in v1: no consent cache, no
  config file, no "remember for this folder" (path/folder-scoped consent
  is forbidden by Agent 14 §13.7; a future GUI per-hash store is §6).
  Re-running a quarantined guest requires the flag every time. That is
  friction, and it is the point — it mirrors §2.1(3)'s per-first-launch
  friction, translated to a CLI where there is no Settings pane.
- **Argv only, deliberately no env var.** Agent 13 made env vars the v1
  control plane for `TL_TRACE`/`TL_MAX_STEPS`, but those tune the
  translator; this flag *is* the consent. An env var would be inherited
  by every child process, settable by the guest's own environment, and
  invisible in `ps`/shell history when consent was given. The GUI host
  of Agent 14 may later trade the flag for a dialog; the CLI trade is:
  explicit, auditable, one token, in the recorded command line.
- Unknown-option discipline (Agent 13 §1) applies: a misspelled
  `--allow-quarentined` is exit 2, not a silent refusal with no hint.

### 4.2 Never modify the attribute

`tl` must not call `removexattr`/`setxattr` on any guest file or bundle,
in any mode, on any path. Rationale, in descending order of importance:

1. It would destroy the signal for every *other* consumer — a later
   native launch on an arm64 Mac would skip Gatekeeper because `tl`
   once ran the guest, i.e. `tl` would launder unvetted code into
   "already assessed" state (§2.1(4) is the system's job, not ours).
2. It would lie: clearing quarantine asserts a first-launch assessment
   happened. Under translation, it didn't (§2.2).
3. Consent, if we ever cache it (§6), belongs in *our* store keyed by
   content hash — never encoded by mutating the guest's provenance.

User-initiated removal outside `tl` (`xattr -dr com.apple.quarantine
Foo.app`, or accepting the app natively once) remains the user's right
and makes the guest "absent" for `tl` purposes. `tl`'s own messages
must not *recommend* it as the workaround (§4.3) — Agent 14 §13.1
forbids asking users to strip quarantine programmatically; the flag is
`tl`'s sanctioned path, and it leaves evidence intact.

### 4.3 Messages and exit code

Refusal (no flag, `present` or `unknown`), exactly one stderr line,
exit **126** (Agent 13: "exists but cannot be executed" — the guest
exists, and we are refusing to execute it; this is not a usage error
and must not be 2, which would blame the command line):

```
tl-run: refusing quarantined guest without --allow-quarantined: <path> (agent=<agent>)
tl-run: refusing guest with unreadable quarantine status (run with --allow-quarantined to override): <path>
```

And a second line naming the sanctioned remedies, without suggesting
xattr removal:

```
tl-run: not assessed by Gatekeeper as a translated guest; if you trust it, re-run with --allow-quarantined, or launch it natively once to let macOS assess it
```

Flagged run, one stderr line, then the guest runs untouched (guest
stdout/stderr purity is Agent 13 §6 and is not compromised by a
translator diagnostic on stderr):

```
tl-run: warning: <path> is quarantined (agent=<agent>); Gatekeeper has not assessed it as a translated guest; running because --allow-quarantined was given
```

Copy rules: say "not assessed", never "malicious"/"unsafe" (§2.3); name
the agent when known (sanitised, §3.5); never claim a signature or a
prior native launch vouches for the translated run (§2.2).

### 4.4 Why refuse rather than warn (and why not refuse absolutely)

- *Warn-and-continue* fails on the two launch surfaces that matter:
  scripts (`tl-run dl.bin 2>/dev/null` is normal usage) and GUI launches
  (`open -a TranslationLayer --args …` detaches stderr entirely —
  Agent 20 §9.3). A control whose signal is routinely discarded is a
  bypass with extra logging.
- *Refuse absolutely* (no override) fails the legitimate case: a
  downloaded arm64 CLI tool or dev build the user has inspected and
  chosen to run — which, on this Intel host, may have *no* native launch
  path at all (§2.2 last row). Absolute refusal would push users to
  `xattr -d` the guest, which is strictly worse (§4.2) and would make
  `tl` the reason users learn to strip quarantine.
- *Interactive prompt* fails because guest stdin belongs to the guest
  (Agent 13 §2), non-TTY runs must behave identically, and a prompt
  answered by `y<Enter>` in a pipeline is warn-and-continue with extra
  steps. The flag is the prompt, answered in advance, in the open.

### 4.5 Interaction with the `.app` host surface

When `tl` is reached through a bundle host (Finder double-click,
drag-and-drop, `open -a … --args`, Agent 20 §9.3) there may be no
terminal to show §4.3's stderr lines. Spec for that future surface,
recorded here so the CLI codes don't silently change meaning under it:
the host must translate the 126 refusal into a user-visible alert
carrying the same text ("quarantined; not assessed; run with
`--allow-quarantined` from a terminal, or launch it natively once"),
never a silent exit. The `--allow-quarantined` spelling is the host's
contract too: it must be threaded through `--args` parsing before the
guest path, and `open`'s own argument handling must not swallow it
(Agent 20 flags `--args` misparsing as a known sharp edge).

## 5. Acceptance tests

Fixtures use a throwaway arm64 binary with a side-effect file, plus a
minimal `.app`-shaped bundle (`Contents/MacOS/<exe>` + `Info.plist`;
whether the bundle *runs* is Agent 17's problem — these tests only need
the refusal to happen first, and the flagged path to reach the loader):

```sh
xattr -w com.apple.quarantine "0081;0;Safari;31-TEST-UUID" <guest>
```

| # | Case | Expected |
|---|---|---|
| 1 | Quarantined bare binary, `tl run` without flag | Exit 126; §4.3 refusal on stderr; guest stdout empty; guest side-effect file **not** created (no guest instruction ran) |
| 2 | Same, with `--allow-quarantined` before binary | Guest runs, exit = guest exit; §4.3 warning on stderr; stdout is guest-only |
| 3 | Quarantined binary, `tl info` | Exit 0; `quarantine: present` + agent/flags lines; no side-effect file |
| 4 | Non-quarantined binary, `tl run` | Runs; no quarantine lines on stderr |
| 5 | `.app`, xattr on bundle root only / on executable only / on both | Refuse in all three sub-cases; flag overrides all three |
| 6 | Executable invoked directly inside `.app`, xattr on root only | Refuse (§1.3(3)) |
| 7 | After any flagged run | `xattr -px com.apple.quarantine` still returns the original value byte-for-byte (§4.2) |
| 8 | Quarantined guest that reads stdin, flagged run with piped stdin | Guest receives the pipe intact — refusal logic consumed nothing (there is no prompt, §4.4) |
| 9 | Malformed quarantine values: empty, no separators, 4 KB of garbage, embedded newline | Refuse without flag; `info` prints sanitised fields (§3.5); no forged extra log lines |
| 10 | `--allow-quarantined` placed **after** the binary path | Refusal still applies (it is a guest arg, §4.1); flagged guest, if it runs via a second correct invocation, sees the string in its argv |
| 11 | Misspelled `--allow-quarentined` | Exit 2 (unknown option), no refusal line |
| 12 | Guest on a filesystem without xattr support (if reproducible in CI) | `info`: `quarantine: unknown`; `run` without flag: 126; with flag: runs |

Tests 1, 7, 10 are the regression-critical ones: they pin "no guest
code ran", "we never strip", and "flag position is semantics".

## 6. Decisions deferred, and to whom

- **Per-hash consent cache / GUI dialog** — Agent 14 §7.2 GuestGate. If
  built, it *adds* a path (dialog consent for the GUI host); it must not
  weaken §4.1 for the CLI, and its key is content hash, never path
  (§4.2(3)). For bundles, "content hash" needs a definition over
  executable slice + `Info.plist` + nested code manifests; do not fake
  it with an executable-only hash and call it bundle consent.
- **`spctl`/XProtect as a hard block** — if a future GuestGate learns a
  guest is a *known-malware* XProtect hit, refusing even with
  `--allow-quarantined` is a defensible escalation. That is a
  known-malware policy, not a quarantine policy; this doc's flag
  overrides quarantine *presence* only and must not be read as
  overriding a future known-bad verdict. Product/security decision,
  Agent 14's table.
- **Nested helpers/frameworks inside `.app`s** — §1.3 checks root +
  main executable in v1. Whether helper xattrs gate helper translation
  belongs to the GUI/broker work (Agents 17/14), when helpers exist.
- **macOS version drift** — Gatekeeper UX (macOS 15's "Open Anyway"
  relocation), xattr flag encodings, and `syspolicyd` behaviour change
  between releases. This doc depends only on presence/absence of one
  attribute, which is the stable surface; re-verify §2.1 wording per
  OS release rather than encoding version-specific behaviour.
- **Logging sink** — §4.3 lines go to stderr (Agent 13 §6). A future
  `.app` host should additionally mirror refusal/override decisions to
  the unified log via its broker (Agent 14 §7.2(6)); the CLI does not
  grow a log file for this in v1.

## 7. One-paragraph summary for the README's safety note

> Downloaded guests carry a `com.apple.quarantine` xattr. Native macOS
> uses it to trigger a Gatekeeper assessment at first launch; `tl`
> loads guests manually, so none of that assessment ever happens — no
> signature check, no notarization look-up, no XProtect scan applies to
> the translated slice. `tl` therefore re-creates the missing gate
> itself: it refuses to execute a quarantined guest unless
> `--allow-quarantined` is given explicitly, it never removes the
> attribute, and absence of the attribute (local builds, `curl`
> downloads) proves nothing. Inspection (`tl info`) is always allowed.
> Only run translated guests you trust, quarantined or not — see
> `agents/14-signing-sandbox.md`.
