# 01 — Opening `.app` bundles: XML `Info.plist` → `CFBundleExecutable`

Status: **drop-in code, verified standalone and in a patched copy of `tl.c`
(not yet merged).** Replaces the XML half of the bundle resolution that is
currently in `src/tl.c` (`plist_exec_xml` / `resolve_app_path`, added by the
first app-bundle integration pass). Binary plists keep working through the
existing `plist_exec_bplist` helper — see §6.2 for the five-line dispatch that
preserves it.

Scope of this agent: **XML** `Info.plist` parsing only, plus the
directory → `Contents/MacOS/<name>` resolution around it. No new files, no
Makefile change, no external dependencies — the code pastes into the single
translation unit `src/tl.c`, whose existing include block already has
everything it needs (`<sys/stat.h>` is already there).

---

## 1. Where this sits

```
tl info|imports|run <path>
        │
        ▼
tl_bundle_resolve()          ← this agent
        │  ├─ not a directory ──────────────► path unchanged (pass-through)
        │  └─ directory ─► Contents/Info.plist ─► tl_plist_get_string()
        │                    └─► Contents/MacOS/<CFBundleExecutable>
        ▼
load_file()  (existing Mach-O loader; fat/thin arm64 selection unchanged)
```

Every mode goes through the resolver exactly once, in `main()`, before any
`load_file()` call. Guest `argv[0]` must end up as the *resolved executable*
path, not the `.app` directory: guest code that derives paths from `argv[0]`
(or crt1, which forwards it to `main`) would otherwise point inside the bundle
root. The current `main()` already achieves this by rewriting
`argv[start]`; §6.4 keeps that trick.

## 2. Audit of the current XML parser (why it is being replaced)

The currently integrated `plist_exec_xml()` is six lines of `strstr`:

```c
static char* plist_exec_xml(const char*s){
    const char*k=strstr(s,"CFBundleExecutable"); if(!k) return NULL;
    const char*v=strstr(k,"<string>"); if(!v) return NULL; v+=8;
    const char*e=strchr(v,'<'); if(!e) return NULL;
    size_t len=e-v; if(!len||len>=512) return NULL;
    char*r=malloc(len+1); memcpy(r,v,len); r[len]=0; return r;
}
```

By inspection, it returns the wrong answer (or nothing) for each of these
realistic plists:

| Input | Current result | Correct result |
|---|---|---|
| `CFBundleExecutable` key inside a **nested** dict/array first, real key later | nested value | real (top-level) value |
| Text `CFBundleExecutable` inside a **comment** or another **string** value | whatever `<string>` follows it | comment/text ignored |
| Key/value spelled with entities, e.g. `&#67;FBundleExecutable`, `A&amp;B` | no match / literal `&amp;` in filename | decoded `CFBundleExecutable`, `A&B` |
| `<string/>` (empty) or `<string class="x">` with attributes | no match / `len==0` → NULL | `EMPTY` / value found |
| Value in `<![CDATA[...]]>` | empty → NULL | CDATA content |
| Malformed file (unclosed tags, junk after `</plist>`) | silently returns a prefix value | `MALFORMED` |

The surrounding `resolve_app_path()` has three softer problems: fixed 4096-byte
path buffers (silent truncation), `read_all_file()` with no size cap that
`fopen()`s a fifo `Info.plist` and blocks forever, no plain-filename check on
the decoded name (a plist value of `../../x` escapes `Contents/MacOS/`), and a
**silent fallback guess** — if no key is found but
`Contents/MacOS/<BundleName>` exists, it runs that. A stale binary from a
previous build under the bundle's name would be executed without a word. This
design removes the guess (§3) and makes every failure above a distinct,
named diagnostic.

Good parts of the current code that are **kept**: `stat()`-based directory
detection, trailing-slash stripping, the `plist_exec_bplist` helper, and the
`argv[start] = resolved` argv₀ fix in `main()`.

## 3. Design decisions

| # | Decision | Choice | Why / rejected alternative |
|---|---|---|---|
| 1 | What is a bundle? | Any path that `stat()`s as a **directory** | Suffix sniffing (`.app`) breaks on renamed bundles and on paths passed with a trailing slash. The `.app` suffix is never consulted. |
| 2 | Plist location | `<dir>/Contents/Info.plist` only | The canonical macOS app layout. Framework `Versions/*/Resources` layouts are a different agent's problem (§8). |
| 3 | Which dict? | **Top-level** `<dict>` in `<plist>` only; nested values skipped whole | §2, first two rows. Case-sensitive tag/key names, as XML requires. A bare `<dict>` root (no `<plist>` wrapper) is `MALFORMED` — plutil/Foundation never emit it. |
| 4 | Duplicate keys | **First occurrence wins**, even if badly typed; later duplicates skipped like any entry | Deterministic, and matches "return on first hit" scanners. The rest of the file is still validated (§4.5), so duplicates cannot smuggle trailing junk past the parser. |
| 5 | Missing key | Hard error `TL_PLIST_E_NOTFOUND`, **no guessing** | Removes the current `<BundleName>` fallback. Real `.app`s always carry the key; the guess mainly risks running a stale/helper binary. (If a dev-convenience guess is ever wanted, gate it behind an env var — not implemented here.) |
| 6 | Value type | Must be `<string>`; anything else is `TL_PLIST_E_TYPE` | `<integer>`, `<true/>`, `<dict>` under the key are authoring bugs: fail by name, don't coerce. |
| 7 | Exec name shape | Plain filename only: non-empty, no `/`, not `.`/`..` | `CFBundleExecutable` is a filename, not a path. This is also the traversal guard: the joined path cannot leave `Contents/MacOS/`. Backslash is a legal POSIX filename byte and is allowed. |
| 8 | Binary checks | Must `stat()` as a **regular file**. `+x` **not** required | `tl` copies/mmaps the bytes itself and never `execve()`s the guest, so a bundle that lost its `+x` bit in transit (zip download) still loads. Directory/fifo/device targets are rejected (a fifo would hang `load_file()`). Symlinks are followed (`stat`, not `lstat`) — symlinked executables are common in assembled bundles. |
| 9 | Encoding | UTF-8 (+ optional BOM) and ASCII. `bplist00` → `E_BINARY`, UTF-16/32 BOM → `E_ENCODING` | Writing a UTF-16 transcoder into the minimal parser buys nothing: both diagnostics tell the user the one-line fix (`plutil -convert xml1`). Binary plists are handled by the existing helper via the §6.2 dispatch. |
| 10 | Limits | Plist ≤ 16 MiB, element nesting ≤ 32, decoded value ≤ caller's buffer (resolver: 1024 B) | Real `Info.plist`s are kilobytes. Caps turn hostile/garbage files into named errors instead of huge allocations or stack exhaustion (§4.3 recursion). |
| 11 | Exit code | **126** for every bundle failure | Matches what `main()`/`info_mode()`/`run_mode()` already return for every `load_file()` failure today. (The `agents/13-cli.md` spec's 127-for-missing-file was never implemented in `tl.c`; existing behavior wins.) |
| 12 | Non-bundles | Pass through unchanged | A regular file, a nonexistent path, a symlink to a file: resolver returns `strdup(path)` and `load_file()` produces its existing diagnostics byte-for-byte. Direct-binary invocation (and the `47-verification-script`, which hardcodes `Contents/MacOS/MiniApp`) is unaffected. |

Key-name comparison needs no key buffer at all: the decoder compares decoded
bytes against the wanted key on the fly (§4.4), so arbitrarily long *other*
keys cost nothing. The API still caps the wanted key at 255 bytes by contract
(`CFBundleExecutable` is 17).

## 4. Parser design (`tl_plist_get_string`)

Single pass over the in-memory bytes with a cursor (`p`/`end`). No allocation,
input never modified, every read bounds-checked against `end`. Four small
mechanisms do all the work:

### 4.1 Misc skipping — `tl_plist_skip_misc`

Between elements it consumes whitespace, `<!-- -->` comments,
`<? … ?>` processing instructions (the `<?xml …?>` declaration is just a PI
here), and `<! … >` declarations with a quote- and bracket-aware scan, so the
Apple `<!DOCTYPE plist PUBLIC "…" "…">` — including a hypothetical internal
subset `<!DOCTYPE x [ <!ENTITY …> ]>` — ends at the right `>`. CDATA is
deliberately *not* misc: between elements it is an error; inside element
content the content loops consume it as opaque text, so a `<` inside
`<![CDATA[…]]>` is never mistaken for a tag.

### 4.2 Tag scanning — `tl_plist_parse_tag`

Reads `<name attr="v" …>` / `<name/>` / `</name>` into a small fixed struct.
Attribute *values* are validated for shape and skipped quote-aware (a `>`
inside quotes does not end the tag — tested); attribute names/values are not
interpreted. Whitespace before `/>` and before a closing tag's `>` is
tolerated. Names longer than the 24-byte tag buffer set `truncated` and
simply never compare equal — consumption continues correctly.

### 4.3 Skipping values — `tl_plist_skip_element` (recursive, depth-capped)

Any non-target value (and any nested subtree) is skipped by structure alone:
start tag → loop { CDATA | comment | PI | child element (recurse, depth+1 ≤
32) | text byte } → matching close tag. Documented leniency: entity spellings
and control bytes *inside skipped text* are not validated — only tag
structure is. That keeps the skipper trivial and fast; the one value we
actually return is validated strictly (§4.4). The depth cap is what stops a
50 000-`<dict>` file from exhausting the stack (tested, §7).

### 4.4 Captured text — `tl_plist_decode_text` + capture sink

Used for `<key>` and the target `<string>` only. Decodes character data until
the matching close tag:

- **entities**: `&amp; &lt; &gt; &quot; &apos;`, decimal `&#233;`, hex
  `&#x20AC;` → codepoint → UTF-8 bytes. Rejects: unknown names, missing `;`,
  no digits, overflow > U+10FFFF, NUL, surrogates, U+FFFE/U+FFFF, and C0
  controls other than tab/LF/CR.
- **CDATA** sections appended raw.
- **raw bytes**: passed through unchanged (bytes ≥ 0x80 are not UTF-8
  validated — POSIX filenames are byte strings, and `stat()` decides);
  raw C0 controls except tab/CR/LF are rejected.

The sink is dual-purpose: for a value it appends to the caller's buffer
(reserving one byte for the NUL; overflow is recorded but decoding continues
to the close tag so the file-position stays meaningful); for a key it
stream-compares against the wanted key (`want_match && want_pos == want_len`
at `</key>` decides the match, so `&#67;FBundleExecutable` matches).

### 4.5 Top-level walk and error precedence

```
sniff (bplist? UTF-32/16 BOM? UTF-8 BOM?) ─► skip_misc ─► <plist> ─► <dict>
loop:  skip_misc ─► </dict>? done
                 └─► <key>…</key> ─► matched && !seen ?
                        ├─ yes: <string> → decode into out     (seen = true)
                        │        ├─ other tag → pending = TYPE, skip body
                        │        ├─ <string/> → pending = EMPTY
                        │        └─ decoded  → EMPTY if len 0, TOOBIG if overflow
                        └─ no:  skip_element(value)
────► </plist> ─► skip_misc ─► EOF? ─► pending ? pending : (seen ? OK : NOTFOUND)
```

Two rules worth stating explicitly:

- **First wins, but validation continues.** A bad-typed first occurrence
  records `pending` and parsing continues to EOF; a later duplicate with a
  good string does not rescue it.
- **Structural damage dominates.** Any malformed structure anywhere
  (unclosed/mismatched tag, junk after `</plist>`, bad entity in a captured
  key/value) returns `TL_PLIST_E_MALFORMED` immediately, even if a
  `TYPE`/`EMPTY`/`TOOBIG` was already recorded. Rationale: once the byte
  stream can't be trusted structurally, the precise sub-error is noise.

A non-`<key>` child of the top dict is `MALFORMED` (plist schema violation),
as is a top-level root that is not `<plist><dict>`.

## 5. Resolver design (`tl_bundle_resolve`) and failure table

```
stat(path) ── fails or not a directory ──► OK, strdup(path)        [pass-through]
     │ directory
     ▼
read <path>/Contents/Info.plist      (stat-before-open, §5.1)
     │ ENOENT/ENOTDIR ─► E_NO_PLIST;  other ─► E_PLIST_READ (+errno)
     ▼
tl_plist_get_string("CFBundleExecutable", execname[1024])
     │ error ─► E_PLIST (+plist status)          diag §5.2
     ▼
plain-filename check ── '/' or "."/".." ─► E_BAD_EXEC_NAME
     ▼
join Contents/MacOS/<execname>; stat ── fails ─► E_NO_BINARY (+errno)
     │ not a regular file ─► E_BINARY_NOT_FILE
     ▼
OK, *resolved_out = that path (malloc'd)
```

`tl_bundle_join` collapses trailing slashes on the directory (never below
`/`) so `Foo.app` and `Foo.app/` resolve identically — tested.

### 5.1 Reading the plist without hanging

`tl_bundle_read_file` does `stat()` **before** `fopen()`: opening a fifo for
reading blocks until a writer appears, so non-regular files are rejected
from the `stat` alone (info: a fifo `Info.plist` returns `E_PLIST_READ`
with `EINVAL` instantly — tested). It then re-checks `S_ISREG` via `fstat()`
on the opened file (closing the check/use race well enough for a local
CLI), enforces the 16 MiB cap from `st_size`, and captures `errno` into an
out-param *before* any `free()`/`fclose()` cleanup, so diagnostics never
print a clobbered errno. The same captured-errno pattern is used for the
binary `stat()` (`E_NO_BINARY`).

### 5.2 Exact diagnostics (all exit 126, `tl-run:` prefix as in `load_file`)

```
tl-run: <path>: directory has no Contents/Info.plist (not a .app bundle?)
tl-run: cannot read <path>/Contents/Info.plist: <strerror>
tl-run: <path>/Contents/Info.plist: CFBundleExecutable: key not found in top-level dict
tl-run: <path>/Contents/Info.plist: CFBundleExecutable: value is not a <string>
tl-run: <path>/Contents/Info.plist: CFBundleExecutable: binary plist (bplist00) not supported; convert with: plutil -convert xml1
tl-run: <path>/Contents/Info.plist: CFBundleExecutable '../evil' must be a plain filename (no '/')
tl-run: <path>/Contents/MacOS/Ghost: No such file or directory
tl-run: <path>/Contents/MacOS/<name> is not a regular file
```

Because the resolver copies the decoded name into a caller buffer
(`execname`) *before* the filename/existence checks, the last three messages
name the exact target. Missing-key vs missing-binary vs bad-type vs
traversal are four different sentences — the thing the old code collapsed
into one fallback guess.

## 6. Code

Paste-ready for `src/tl.c`. Placement and wiring are in §6.1–§6.4 after the
code; the block itself is self-contained given `tl.c`'s existing headers.

```c
/* ---- .app bundle: XML Info.plist -> CFBundleExecutable (agents-app/01) ----
 * Paste into src/tl.c in place of plist_exec_xml(), just above
 * resolve_app_path(). Uses only headers tl.c already includes
 * (<sys/stat.h> is already there). No new files, no Makefile change:
 * tl.c is a single translation unit built by the existing `tl:` rule. */
typedef enum {
    TL_PLIST_OK = 0,
    TL_PLIST_E_INVAL = -1,      /* NULL arg, zero-size out buffer, key >255 B */
    TL_PLIST_E_NOTFOUND = -2,   /* key absent from the top-level <dict> */
    TL_PLIST_E_TYPE = -3,       /* key present, value is not <string> */
    TL_PLIST_E_EMPTY = -4,      /* <string></string> or <string/> */
    TL_PLIST_E_BINARY = -5,     /* bplist00: convert with plutil first */
    TL_PLIST_E_ENCODING = -6,   /* UTF-16/32: convert with plutil first */
    TL_PLIST_E_MALFORMED = -7,  /* structural / entity error, junk at EOF */
    TL_PLIST_E_TOOBIG = -8      /* captured value exceeds caller's buffer */
} tl_plist_status_t;

static const char *tl_plist_strerror(tl_plist_status_t st)
{
    switch (st) {
    case TL_PLIST_OK:         return "ok";
    case TL_PLIST_E_INVAL:    return "invalid argument";
    case TL_PLIST_E_NOTFOUND: return "key not found in top-level dict";
    case TL_PLIST_E_TYPE:     return "value is not a <string>";
    case TL_PLIST_E_EMPTY:    return "value is empty";
    case TL_PLIST_E_BINARY:   return "binary plist (bplist00) not supported; "
                                    "convert with: plutil -convert xml1";
    case TL_PLIST_E_ENCODING: return "UTF-16/UTF-32 plist not supported; "
                                    "convert with: plutil -convert xml1";
    case TL_PLIST_E_MALFORMED:return "malformed XML plist";
    case TL_PLIST_E_TOOBIG:   return "value too large for output buffer";
    }
    return "unknown plist error";
}

#define TL_PLIST_MAX_FILE_BYTES (16u * 1024u * 1024u)
#define TL_PLIST_MAX_DEPTH      32
#define TL_PLIST_TAG_BUFSZ      24
#define TL_PLIST_KEY_MAX        255

typedef struct { const unsigned char *p, *end; } tl_plist_parser_t;

typedef struct {
    char name[TL_PLIST_TAG_BUFSZ];
    bool closing, self_closing, truncated;
} tl_plist_tag_t;

/* Capture decoded character data. Exactly one sink is used per element:
 * `out` (value capture, caller buffer) or `want` (key capture: compare the
 * decoded bytes against `want` on the fly, no key buffer needed). */
typedef struct {
    char        *out; size_t out_cap, out_len; bool out_overflow;
    const char  *want; size_t want_len, want_pos; bool want_match;
} tl_plist_capture_t;

static bool tl_plist_at(const tl_plist_parser_t *ps, const char *lit)
{
    size_t n = strlen(lit);
    return (size_t)(ps->end - ps->p) >= n && !memcmp(ps->p, lit, n);
}

static void tl_plist_skip_ws(tl_plist_parser_t *ps)
{
    while (ps->p < ps->end && (*ps->p == ' ' || *ps->p == '\t' ||
                               *ps->p == '\r' || *ps->p == '\n'))
        ps->p++;
}

static bool tl_plist_consume_until(tl_plist_parser_t *ps, const char *term)
{
    size_t n = strlen(term);
    while ((size_t)(ps->end - ps->p) >= n) {
        if (!memcmp(ps->p, term, n)) { ps->p += n; return true; }
        ps->p++;
    }
    return false;
}

/* Skip a <!...> declaration (DOCTYPE): '>' inside quotes or inside an
 * internal subset [...] does not end it. */
static bool tl_plist_skip_decl(tl_plist_parser_t *ps)
{
    unsigned char quote = 0;
    int bracket = 0;
    ps->p += 2; /* "<!" */
    while (ps->p < ps->end) {
        unsigned char c = *ps->p++;
        if (quote) { if (c == quote) quote = 0; continue; }
        if (c == '"' || c == '\'') quote = c;
        else if (c == '[') bracket++;
        else if (c == ']' && bracket > 0) bracket--;
        else if (c == '>' && bracket == 0) return true;
    }
    return false;
}

/* Whitespace, comments, processing instructions, declarations. CDATA is
 * deliberately not misc: at element level it is an error, inside element
 * content it is handled by the content loops. */
static bool tl_plist_skip_misc(tl_plist_parser_t *ps)
{
    for (;;) {
        tl_plist_skip_ws(ps);
        if (tl_plist_at(ps, "<!--")) {
            if (!tl_plist_consume_until(ps, "-->")) return false;
        } else if (tl_plist_at(ps, "<?")) {
            if (!tl_plist_consume_until(ps, "?>")) return false;
        } else if (tl_plist_at(ps, "<!") && !tl_plist_at(ps, "<![CDATA[")) {
            if (!tl_plist_skip_decl(ps)) return false;
        } else {
            return true;
        }
    }
}

static bool tl_plist_tag_name_eq(const tl_plist_tag_t *t, const char *name)
{
    return !t->truncated && !strcmp(t->name, name);
}

/* Parse one tag at ps->p (must be '<', not a comment/PI/CDATA/decl).
 * Attributes are validated for shape and skipped; a '>' inside a quoted
 * attribute value does not end the tag. Whitespace before "/>" and before
 * the '>' of a closing tag is tolerated. */
static bool tl_plist_parse_tag(tl_plist_parser_t *ps, tl_plist_tag_t *t)
{
    size_t nlen = 0;
    memset(t, 0, sizeof(*t));
    if (ps->p >= ps->end || *ps->p != '<') return false;
    ps->p++;
    if (ps->p < ps->end && *ps->p == '/') { t->closing = true; ps->p++; }
    while (ps->p < ps->end) {
        unsigned char c = *ps->p;
        if (!c || !(isalnum(c) || c == '_' || c == '-' || c == '.' || c == ':'))
            break;
        if (nlen < sizeof(t->name) - 1) t->name[nlen] = (char)c;
        else t->truncated = true;
        nlen++; ps->p++;
    }
    if (nlen == 0) return false;
    t->name[nlen < sizeof(t->name) ? nlen : sizeof(t->name) - 1] = '\0';
    for (;;) {
        tl_plist_skip_ws(ps);
        if (ps->p >= ps->end) return false;
        if (*ps->p == '>') { ps->p++; return true; }
        if (*ps->p == '/') {
            if (t->closing) return false;
            ps->p++;
            tl_plist_skip_ws(ps);
            if (ps->p < ps->end && *ps->p == '>') {
                ps->p++; t->self_closing = true; return true;
            }
            return false;
        }
        if (t->closing) return false; /* attributes on a closing tag */
        while (ps->p < ps->end) {     /* attribute name */
            unsigned char c = *ps->p;
            if (c == ' ' || c == '\t' || c == '\r' || c == '\n' ||
                c == '=' || c == '>' || c == '/' || c == '\0') break;
            ps->p++;
        }
        tl_plist_skip_ws(ps);
        if (ps->p >= ps->end || *ps->p != '=') return false;
        ps->p++;
        tl_plist_skip_ws(ps);
        if (ps->p >= ps->end || (*ps->p != '"' && *ps->p != '\'')) return false;
        {
            unsigned char q = *ps->p++;
            while (ps->p < ps->end && *ps->p != q) ps->p++;
            if (ps->p >= ps->end) return false;
            ps->p++; /* closing quote */
        }
    }
}

static void tl_plist_capture_byte(tl_plist_capture_t *cap, unsigned char c)
{
    if (cap->want) {
        if (cap->want_pos >= cap->want_len ||
            (unsigned char)cap->want[cap->want_pos] != c)
            cap->want_match = false;
        cap->want_pos++;
    }
    if (cap->out) {
        if (cap->out_len < cap->out_cap - 1) /* keep one byte for the NUL */
            cap->out[cap->out_len] = (char)c;
        else
            cap->out_overflow = true;
        cap->out_len++;
    }
}

static void tl_plist_capture_cp(tl_plist_capture_t *cap, uint32_t cp)
{
    unsigned char b[4];
    int n, i;
    if (cp < 0x80) { b[0] = (unsigned char)cp; n = 1; }
    else if (cp < 0x800) {
        b[0] = 0xC0 | (cp >> 6); b[1] = 0x80 | (cp & 0x3F); n = 2;
    } else if (cp < 0x10000) {
        b[0] = 0xE0 | (cp >> 12); b[1] = 0x80 | ((cp >> 6) & 0x3F);
        b[2] = 0x80 | (cp & 0x3F); n = 3;
    } else {
        b[0] = 0xF0 | (cp >> 18); b[1] = 0x80 | ((cp >> 12) & 0x3F);
        b[2] = 0x80 | ((cp >> 6) & 0x3F); b[3] = 0x80 | (cp & 0x3F); n = 4;
    }
    for (i = 0; i < n; i++) tl_plist_capture_byte(cap, b[i]);
}

static bool tl_plist_bad_raw(unsigned char c)
{
    return c < 0x20 && c != '\t' && c != '\r' && c != '\n';
}

/* Decode one &...; reference at ps->p (which is '&'). */
static bool tl_plist_decode_entity(tl_plist_parser_t *ps, uint32_t *out_cp)
{
    char name[8];
    size_t nlen = 0;
    ps->p++; /* '&' */
    if (ps->p < ps->end && *ps->p == '#') {
        uint32_t cp = 0;
        int any = 0, hex = 0, overflow = 0;
        ps->p++;
        if (ps->p < ps->end && (*ps->p == 'x' || *ps->p == 'X')) {
            hex = 1; ps->p++;
        }
        while (ps->p < ps->end) {
            unsigned char c = *ps->p;
            int digit;
            if (hex) {
                if (c >= '0' && c <= '9') digit = c - '0';
                else if (c >= 'a' && c <= 'f') digit = c - 'a' + 10;
                else if (c >= 'A' && c <= 'F') digit = c - 'A' + 10;
                else break;
            } else {
                if (c < '0' || c > '9') break;
                digit = c - '0';
            }
            any = 1;
            if (!overflow) {
                cp = cp * (hex ? 16u : 10u) + (uint32_t)digit;
                if (cp > 0x10FFFFu) overflow = 1;
            }
            ps->p++;
        }
        if (!any || overflow || ps->p >= ps->end || *ps->p != ';') return false;
        ps->p++;
        if (cp == 0 || (cp >= 0xD800 && cp <= 0xDFFF) ||
            cp == 0xFFFE || cp == 0xFFFF ||
            (cp < 0x20 && cp != '\t' && cp != '\n' && cp != '\r'))
            return false;
        *out_cp = cp;
        return true;
    }
    while (ps->p < ps->end && isalnum(*ps->p)) {
        if (nlen < sizeof(name) - 1) name[nlen] = (char)*ps->p;
        nlen++; ps->p++;
    }
    if (nlen == 0 || nlen >= sizeof(name) ||
        ps->p >= ps->end || *ps->p != ';')
        return false;
    ps->p++;
    name[nlen] = '\0';
    if (!strcmp(name, "amp"))       *out_cp = '&';
    else if (!strcmp(name, "lt"))   *out_cp = '<';
    else if (!strcmp(name, "gt"))   *out_cp = '>';
    else if (!strcmp(name, "quot")) *out_cp = '"';
    else if (!strcmp(name, "apos")) *out_cp = '\'';
    else return false;
    return true;
}

/* Decode character data (entities + CDATA) up to and including the closing
 * tag `close_name`. Returns false on any structural/entity error. On true,
 * inspect cap->out_overflow / cap->want_match. */
static bool tl_plist_decode_text(tl_plist_parser_t *ps, const char *close_name,
                                 tl_plist_capture_t *cap)
{
    for (;;) {
        unsigned char c;
        if (ps->p >= ps->end) return false;
        if (tl_plist_at(ps, "<![CDATA[")) {
            const unsigned char *s, *q;
            ps->p += 9;
            s = ps->p;
            q = s;
            for (;;) {
                if (ps->end - q < 3) return false;
                if (!memcmp(q, "]]>", 3)) break;
                q++;
            }
            while (s < q) {
                if (tl_plist_bad_raw(*s)) return false;
                tl_plist_capture_byte(cap, *s++);
            }
            ps->p = q + 3;
            continue;
        }
        c = *ps->p;
        if (c == '<') {
            tl_plist_tag_t t;
            if (!tl_plist_parse_tag(ps, &t)) return false;
            return t.closing && tl_plist_tag_name_eq(&t, close_name);
        }
        if (c == '&') {
            uint32_t cp;
            if (!tl_plist_decode_entity(ps, &cp)) return false;
            tl_plist_capture_cp(cap, cp);
            continue;
        }
        if (tl_plist_bad_raw(c)) return false;
        tl_plist_capture_byte(cap, c);
        ps->p++;
    }
}

/* Skip the body of an element whose start tag `start` was just parsed,
 * up to and including its matching close tag. Content is not decoded:
 * text bytes and entity spellings in skipped subtrees are not validated
 * (documented leniency) -- tag structure still is. CDATA is consumed as
 * opaque text so a '<' inside it is not mistaken for a tag. */
static bool tl_plist_skip_body(tl_plist_parser_t *ps,
                               const tl_plist_tag_t *start, int depth);

static bool tl_plist_skip_element(tl_plist_parser_t *ps, int depth)
{
    tl_plist_tag_t t;
    if (depth > TL_PLIST_MAX_DEPTH) return false;
    if (ps->p >= ps->end || *ps->p != '<') return false;
    if (!tl_plist_parse_tag(ps, &t) || t.closing) return false;
    if (t.self_closing) return true;
    return tl_plist_skip_body(ps, &t, depth);
}

static bool tl_plist_skip_body(tl_plist_parser_t *ps,
                               const tl_plist_tag_t *start, int depth)
{
    for (;;) {
        if (ps->p >= ps->end) return false;
        if (tl_plist_at(ps, "<![CDATA[")) {
            ps->p += 9;
            if (!tl_plist_consume_until(ps, "]]>")) return false;
            continue;
        }
        if (*ps->p == '<') {
            if (tl_plist_at(ps, "<!--")) {
                if (!tl_plist_consume_until(ps, "-->")) return false;
                continue;
            }
            if (tl_plist_at(ps, "<?")) {
                if (!tl_plist_consume_until(ps, "?>")) return false;
                continue;
            }
            if (tl_plist_at(ps, "</")) {
                tl_plist_tag_t t;
                if (!tl_plist_parse_tag(ps, &t)) return false;
                return tl_plist_tag_name_eq(&t, start->name);
            }
            if (tl_plist_at(ps, "<!")) return false;
            if (!tl_plist_skip_element(ps, depth + 1)) return false;
            continue;
        }
        ps->p++; /* skipped text byte: '<' already handled above */
    }
}

/*
 * Parse an XML property list held in memory and copy the decoded value of
 * the top-level dict entry `key` into `out` (NUL-terminated on TL_PLIST_OK).
 *
 * Only the top-level <dict> inside <plist> is consulted; a nested dict or
 * array that happens to contain the same key is skipped whole. The first
 * top-level occurrence of `key` wins (later duplicates are skipped like
 * any other entry). The rest of the document is still validated after a
 * hit, so trailing junk is TL_PLIST_E_MALFORMED, not a silent success;
 * a structural error anywhere dominates a recorded TYPE/EMPTY/TOOBIG.
 * No allocation; `data` is never modified. `key` must be <= 255 bytes.
 */
static tl_plist_status_t tl_plist_get_string(const unsigned char *data,
                                             size_t len, const char *key,
                                             char *out, size_t outsz)
{
    tl_plist_parser_t ps;
    tl_plist_tag_t t;
    tl_plist_status_t pending = TL_PLIST_OK;
    bool seen = false, dict_closed = false;

    if (!data || !key || !out || outsz == 0) return TL_PLIST_E_INVAL;
    if (strlen(key) > TL_PLIST_KEY_MAX) return TL_PLIST_E_INVAL;
    out[0] = '\0';
    if (len >= 6 && !memcmp(data, "bplist", 6)) return TL_PLIST_E_BINARY;
    if (len >= 4 && ((data[0] == 0xFF && data[1] == 0xFE &&
                      data[2] == 0 && data[3] == 0) ||
                     (data[0] == 0 && data[1] == 0 &&
                      data[2] == 0xFE && data[3] == 0xFF)))
        return TL_PLIST_E_ENCODING; /* UTF-32 */
    ps.p = data; ps.end = data + len;
    if (len >= 3 && data[0] == 0xEF && data[1] == 0xBB && data[2] == 0xBF)
        ps.p += 3; /* UTF-8 BOM */
    else if (len >= 2 && ((data[0] == 0xFF && data[1] == 0xFE) ||
                          (data[0] == 0xFE && data[1] == 0xFF)))
        return TL_PLIST_E_ENCODING; /* UTF-16 */

    if (!tl_plist_skip_misc(&ps)) return TL_PLIST_E_MALFORMED;
    if (ps.p >= ps.end || *ps.p != '<' || !tl_plist_parse_tag(&ps, &t) ||
        t.closing || t.self_closing || !tl_plist_tag_name_eq(&t, "plist"))
        return TL_PLIST_E_MALFORMED;
    if (!tl_plist_skip_misc(&ps)) return TL_PLIST_E_MALFORMED;
    if (ps.p >= ps.end || *ps.p != '<' || !tl_plist_parse_tag(&ps, &t) ||
        t.closing || !tl_plist_tag_name_eq(&t, "dict"))
        return TL_PLIST_E_MALFORMED;

    if (t.self_closing) {
        dict_closed = true; /* <dict/>: empty, key is simply absent */
    }
    while (!dict_closed) {
        tl_plist_capture_t kcap;
        bool matched;
        if (!tl_plist_skip_misc(&ps)) return TL_PLIST_E_MALFORMED;
        if (ps.p >= ps.end || *ps.p != '<') return TL_PLIST_E_MALFORMED;
        if (tl_plist_at(&ps, "</")) {
            if (!tl_plist_parse_tag(&ps, &t) ||
                !tl_plist_tag_name_eq(&t, "dict"))
                return TL_PLIST_E_MALFORMED;
            dict_closed = true;
            break;
        }
        if (!tl_plist_parse_tag(&ps, &t) || t.closing ||
            !tl_plist_tag_name_eq(&t, "key"))
            return TL_PLIST_E_MALFORMED; /* non-<key> child of top dict */
        memset(&kcap, 0, sizeof(kcap));
        kcap.want = key; kcap.want_len = strlen(key); kcap.want_match = true;
        if (t.self_closing) {
            matched = (kcap.want_len == 0);
        } else {
            if (!tl_plist_decode_text(&ps, "key", &kcap))
                return TL_PLIST_E_MALFORMED;
            matched = kcap.want_match && kcap.want_pos == kcap.want_len;
        }
        if (!tl_plist_skip_misc(&ps)) return TL_PLIST_E_MALFORMED;

        if (matched && !seen) {
            tl_plist_tag_t v;
            seen = true; /* first occurrence wins, even when badly typed */
            if (ps.p >= ps.end || *ps.p != '<' ||
                !tl_plist_parse_tag(&ps, &v) || v.closing)
                return TL_PLIST_E_MALFORMED;
            if (!tl_plist_tag_name_eq(&v, "string")) {
                pending = TL_PLIST_E_TYPE;
                if (!v.self_closing && !tl_plist_skip_body(&ps, &v, 1))
                    return TL_PLIST_E_MALFORMED;
            } else if (v.self_closing) {
                pending = TL_PLIST_E_EMPTY;
            } else {
                tl_plist_capture_t vcap;
                memset(&vcap, 0, sizeof(vcap));
                vcap.out = out; vcap.out_cap = outsz;
                if (!tl_plist_decode_text(&ps, "string", &vcap))
                    return TL_PLIST_E_MALFORMED;
                if (vcap.out_overflow) pending = TL_PLIST_E_TOOBIG;
                else if (vcap.out_len == 0) pending = TL_PLIST_E_EMPTY;
                else out[vcap.out_len] = '\0';
            }
        } else {
            if (!tl_plist_skip_element(&ps, 1))
                return TL_PLIST_E_MALFORMED;
        }
    }

    if (!tl_plist_skip_misc(&ps)) return TL_PLIST_E_MALFORMED;
    if (ps.p >= ps.end || *ps.p != '<' || !tl_plist_parse_tag(&ps, &t) ||
        !t.closing || !tl_plist_tag_name_eq(&t, "plist"))
        return TL_PLIST_E_MALFORMED;
    if (!tl_plist_skip_misc(&ps)) return TL_PLIST_E_MALFORMED;
    if (ps.p != ps.end) return TL_PLIST_E_MALFORMED; /* trailing junk */

    if (pending != TL_PLIST_OK) return pending;
    return seen ? TL_PLIST_OK : TL_PLIST_E_NOTFOUND;
}

/* ---------------- .app bundle resolution ---------------- */

typedef enum {
    TL_BUNDLE_OK = 0,
    TL_BUNDLE_E_INVAL = -1,
    TL_BUNDLE_E_NO_PLIST = -2,     /* directory without Contents/Info.plist */
    TL_BUNDLE_E_PLIST_READ = -3,   /* *err_out holds the errno cause */
    TL_BUNDLE_E_PLIST = -4,        /* parse failed; *plist_out says why */
    TL_BUNDLE_E_BAD_EXEC_NAME = -5,/* '/' in name, or "." / ".." */
    TL_BUNDLE_E_NO_BINARY = -6,    /* Contents/MacOS/<exec> not there;
                                      *err_out holds the errno cause */
    TL_BUNDLE_E_BINARY_NOT_FILE = -7,
    TL_BUNDLE_E_NOMEM = -8
} tl_bundle_status_t;

static const char *tl_bundle_strerror(tl_bundle_status_t st)
{
    switch (st) {
    case TL_BUNDLE_OK:                return "ok";
    case TL_BUNDLE_E_INVAL:           return "invalid argument";
    case TL_BUNDLE_E_NO_PLIST:        return "no Contents/Info.plist";
    case TL_BUNDLE_E_PLIST_READ:      return "cannot read Contents/Info.plist";
    case TL_BUNDLE_E_PLIST:           return "bad Contents/Info.plist";
    case TL_BUNDLE_E_BAD_EXEC_NAME:   return "CFBundleExecutable is not a plain filename";
    case TL_BUNDLE_E_NO_BINARY:       return "Contents/MacOS executable not found";
    case TL_BUNDLE_E_BINARY_NOT_FILE: return "Contents/MacOS executable is not a regular file";
    case TL_BUNDLE_E_NOMEM:           return "out of memory";
    }
    return "unknown bundle error";
}

/* Join dir + "/" + suffix, collapsing any trailing '/'s on dir (but never
 * below the root "/"). Returns malloc'd string or NULL. */
static char *tl_bundle_join(const char *dir, const char *suffix)
{
    size_t dlen = strlen(dir), slen = strlen(suffix);
    int slash;
    char *r;
    while (dlen > 1 && dir[dlen - 1] == '/') dlen--;
    slash = !(dlen == 1 && dir[0] == '/');
    r = malloc(dlen + (size_t)slash + slen + 1);
    if (!r) return NULL;
    memcpy(r, dir, dlen);
    if (slash) r[dlen++] = '/';
    memcpy(r + dlen, suffix, slen + 1);
    return r;
}

/* Read a regular file of at most TL_PLIST_MAX_FILE_BYTES. On failure
 * returns false and stores the errno cause in *err_out (captured before
 * any cleanup, so callers do not race free()/fclose() errno clobbering). */
static bool tl_bundle_read_file(const char *path, unsigned char **out_data,
                                size_t *out_len, int *err_out)
{
    FILE *f;
    struct stat st;
    unsigned char *buf;
    size_t sz;
    /* stat() before fopen(): opening a fifo for reading would block until
     * a writer appears, so non-regular files are rejected without ever
     * opening them. (TOCTOU between the two stats is harmless here: the
     * fstat() below re-checks the type of the opened file.) */
    if (stat(path, &st) != 0) { *err_out = errno; return false; }
    if (!S_ISREG(st.st_mode)) {
        *err_out = S_ISDIR(st.st_mode) ? EISDIR : EINVAL;
        return false;
    }
    f = fopen(path, "rb");
    if (!f) { *err_out = errno; return false; }
    if (fstat(fileno(f), &st) != 0 || !S_ISREG(st.st_mode)) {
        *err_out = errno ? errno : EINVAL;
        fclose(f); return false;
    }
    if (st.st_size < 0 || (uint64_t)st.st_size > TL_PLIST_MAX_FILE_BYTES) {
        *err_out = EFBIG; fclose(f); return false;
    }
    sz = (size_t)st.st_size;
    buf = malloc(sz ? sz : 1);
    if (!buf) { *err_out = ENOMEM; fclose(f); return false; }
    if (sz && fread(buf, 1, sz, f) != sz) {
        *err_out = errno ? errno : EIO;
        free(buf); fclose(f); return false;
    }
    fclose(f);
    *out_data = buf; *out_len = sz;
    return true;
}

/*
 * Resolve `path` to the Mach-O executable tl.c should load.
 *
 * - Not a directory (regular file, symlink to one, nonexistent, ...):
 *   *resolved_out = strdup(path), TL_BUNDLE_OK. Pass-through preserves
 *   load_file()'s existing diagnostics byte for byte.
 * - Directory: read <path>/Contents/Info.plist, take CFBundleExecutable,
 *   resolve <path>/Contents/MacOS/<name>. The name must be a plain
 *   filename (no '/', not "." or "..") so it cannot escape Contents/MacOS.
 *   The target must be a regular file; execute permission is deliberately
 *   NOT required -- tl mmaps/copies the bytes itself and never execve()s
 *   the guest, so a bundle that lost its +x bit in transit still loads.
 *
 * On TL_BUNDLE_OK, *resolved_out is malloc'd (caller frees). On error it
 * is NULL; *plist_out (if non-NULL) receives the tl_plist_status_t for
 * TL_BUNDLE_E_PLIST, and *err_out (if non-NULL) the errno cause for
 * PLIST_READ / NO_BINARY. If exec_out/exec_outsz are given, the decoded
 * CFBundleExecutable name is copied there as soon as it parses (before
 * the plain-filename and existence checks), so diagnostics can name the
 * missing/bad target; pass NULL/0 to skip.
 */
static tl_bundle_status_t tl_bundle_resolve(const char *path,
                                            char **resolved_out,
                                            tl_plist_status_t *plist_out,
                                            int *err_out,
                                            char *exec_out, size_t exec_outsz)
{
    struct stat st;
    char *plist_path, *bin_path, execname[1024];
    unsigned char *data = NULL;
    size_t len = 0;
    char suffix[1200];
    tl_plist_status_t pst;
    int n;

    if (!path || !*path || !resolved_out) return TL_BUNDLE_E_INVAL;
    *resolved_out = NULL;
    if (plist_out) *plist_out = TL_PLIST_OK;
    if (err_out) *err_out = 0;
    if (exec_out && exec_outsz) exec_out[0] = '\0';

    if (stat(path, &st) != 0 || !S_ISDIR(st.st_mode)) {
        *resolved_out = strdup(path);
        return *resolved_out ? TL_BUNDLE_OK : TL_BUNDLE_E_NOMEM;
    }

    plist_path = tl_bundle_join(path, "Contents/Info.plist");
    if (!plist_path) return TL_BUNDLE_E_NOMEM;
    {
        int rerr = 0;
        bool ok = tl_bundle_read_file(plist_path, &data, &len, &rerr);
        free(plist_path);
        if (!ok) {
            if (err_out) *err_out = rerr;
            return (rerr == ENOENT || rerr == ENOTDIR)
                       ? TL_BUNDLE_E_NO_PLIST : TL_BUNDLE_E_PLIST_READ;
        }
    }

    pst = tl_plist_get_string(data, len, "CFBundleExecutable",
                              execname, sizeof(execname));
    free(data);
    if (pst != TL_PLIST_OK) {
        if (plist_out) *plist_out = pst;
        return TL_BUNDLE_E_PLIST;
    }
    if (exec_out && exec_outsz)
        snprintf(exec_out, exec_outsz, "%s", execname);
    /* execname is NUL-terminated and non-empty here (parser guarantees
     * both); only the plain-filename rule remains. */
    if (strchr(execname, '/') || !strcmp(execname, ".") ||
        !strcmp(execname, ".."))
        return TL_BUNDLE_E_BAD_EXEC_NAME;

    n = snprintf(suffix, sizeof(suffix), "Contents/MacOS/%s", execname);
    if (n < 0 || (size_t)n >= sizeof(suffix))
        return TL_BUNDLE_E_BAD_EXEC_NAME; /* unreachable: 1024 + 15 < 1200 */
    bin_path = tl_bundle_join(path, suffix);
    if (!bin_path) return TL_BUNDLE_E_NOMEM;
    if (stat(bin_path, &st) != 0) {
        if (err_out) *err_out = errno;
        free(bin_path);
        return TL_BUNDLE_E_NO_BINARY;
    }
    if (!S_ISREG(st.st_mode)) {
        free(bin_path);
        return TL_BUNDLE_E_BINARY_NOT_FILE;
    }
    *resolved_out = bin_path;
    return TL_BUNDLE_OK;
}

/* One-line diagnostic, tl.c style (prefix "tl-run:" even in info mode,
 * matching load_file()'s existing messages). `err` is the errno captured
 * by tl_bundle_resolve(), not the live errno at print time. */
static void tl_bundle_report(const char *path, tl_bundle_status_t bst,
                             tl_plist_status_t pst, int err,
                             const char *execname)
{
    switch (bst) {
    case TL_BUNDLE_E_NO_PLIST:
        fprintf(stderr, "tl-run: %s: directory has no Contents/Info.plist "
                        "(not a .app bundle?)\n", path);
        break;
    case TL_BUNDLE_E_PLIST_READ:
        fprintf(stderr, "tl-run: cannot read %s/Contents/Info.plist: %s\n",
                path, strerror(err ? err : EIO));
        break;
    case TL_BUNDLE_E_PLIST:
        fprintf(stderr, "tl-run: %s/Contents/Info.plist: "
                        "CFBundleExecutable: %s\n",
                path, tl_plist_strerror(pst));
        break;
    case TL_BUNDLE_E_BAD_EXEC_NAME:
        fprintf(stderr, "tl-run: %s/Contents/Info.plist: CFBundleExecutable "
                        "'%s' must be a plain filename (no '/')\n",
                path, execname && *execname ? execname : "?");
        break;
    case TL_BUNDLE_E_NO_BINARY:
        fprintf(stderr, "tl-run: %s/Contents/MacOS/%s: %s\n",
                path, execname && *execname ? execname : "?",
                strerror(err ? err : ENOENT));
        break;
    case TL_BUNDLE_E_BINARY_NOT_FILE:
        fprintf(stderr, "tl-run: %s/Contents/MacOS/%s is not a regular file\n",
                path, execname && *execname ? execname : "?");
        break;
    default:
        fprintf(stderr, "tl-run: %s: %s\n", path, tl_bundle_strerror(bst));
        break;
    }
}
```

### 6.1 Placement

Replace the body of `plist_exec_xml()` with the block above. That location —
after `plist_exec_bplist`, immediately before `resolve_app_path` — matters
for §6.2: `plist_exec_bplist` must already be declared when
`tl_bundle_resolve` calls it. No other ordering constraints; `tl.c` already
includes `<sys/stat.h>`, `<stdbool.h>`, `<ctype.h>`, `<errno.h>`, `<unistd.h>`.

### 6.2 Keep binary plists working (dispatch hunk)

The block above is XML-only by design (`tl_plist_get_string` returns
`E_BINARY` on `bplist00`). To avoid regressing bundles that work today,
replace the parse call inside `tl_bundle_resolve` with this dispatch
(uses the existing helper kept above it):

```c
    if (len >= 8 && !memcmp(data, "bplist00", 8)) {
        char *v = plist_exec_bplist(data, len); /* existing helper, kept */
        free(data);
        if (!v) {
            if (plist_out) *plist_out = TL_PLIST_E_BINARY;
            return TL_BUNDLE_E_PLIST;
        }
        if (strlen(v) >= sizeof(execname)) {
            free(v);
            if (plist_out) *plist_out = TL_PLIST_E_TOOBIG;
            return TL_BUNDLE_E_PLIST;
        }
        strcpy(execname, v); free(v);
    } else {
        pst = tl_plist_get_string(data, len, "CFBundleExecutable",
                                  execname, sizeof(execname));
        free(data);
        if (pst != TL_PLIST_OK) {
            if (plist_out) *plist_out = pst;
            return TL_BUNDLE_E_PLIST;
        }
    }
```

This replaces the six lines
`pst = tl_plist_get_string(data, len, "CFBundleExecutable", execname, sizeof(execname));`
`free(data);` + the `if (pst != TL_PLIST_OK) { … return TL_BUNDLE_E_PLIST; }` block
in `tl_bundle_resolve`.

Known limitation inherited from the helper: its UTF-16 string reader
substitutes `?` for non-ASCII (`bplist_read_string`, type 6), so a binary
plist whose *executable name* is non-ASCII would resolve to the wrong file
and fail as `E_NO_BINARY`. Hardening that reader is the binary-plist agent's
job; it slots in behind this same dispatch unchanged.

### 6.3 `info_mode`: print the bundle line

```c
static int info_mode(const char*path,const char*bundle){
    if(!load_file(path)) return 126;
    printf("file: %s\n",path);
    if(bundle) printf("bundle: %s\n",bundle);
```

### 6.4 `main()`: one resolver call, existing argv₀ trick kept

Replace the three current lines
`char *resolved=resolve_app_path(path); if(!resolved) return 126;`
`path=resolved; argv[start]=resolved;` with:

```c
    char *binpath=NULL; tl_plist_status_t pst=TL_PLIST_OK; int berr=0;
    char execname[1024]="";
    tl_bundle_status_t bst=tl_bundle_resolve(path,&binpath,&pst,&berr,execname,sizeof(execname));
    if(bst!=TL_BUNDLE_OK){ tl_bundle_report(path,bst,pst,berr,execname); return 126; }
    int is_bundle=strcmp(binpath,path)!=0;
    const char *bundle_path=is_bundle?path:NULL;
    path=binpath; argv[start]=binpath; /* guest argv[0] = resolved exe */
```

and change the info dispatch line to
`if(!strcmp(mode,"info")) return info_mode(path,bundle_path);`.
Nothing else in `main()` changes: `imports` and `run` already use `path`,
which now means the resolved executable, and `argv[start]=binpath` keeps
guest argv₀ correct in run mode (for a pass-through path `binpath` is a copy
with identical text, so argv₀ is unchanged). `binpath` is deliberately not
freed — process-lifetime allocation, exactly like the `resolved` string it
replaces and like `load_file()`'s never-freed file buffer.

Then delete the now-dead `read_all_file()`, `plist_exec_xml()` (replaced by
§6.1), and `resolve_app_path()`. **Behavior change to note:** the old
silent `<BundleName>` fallback (§3 #5) goes away with `resolve_app_path`;
bundles without a usable `CFBundleExecutable` now fail with the §5.2
diagnostics instead of guessing.

## 7. Verification (performed on this design's code)

All tests were run against the exact code in §6 (extracted from this file),
compiled `clang -std=c11 -Wall -Wextra -Werror`, plus a patched copy of the
real `tl.c` built with the Makefile flags (`-arch x86_64`, SDK sysroot).

**Parser unit tests — 43/43 pass.** Groups: basic hit; target key second;
nested-dict/array same-key ignored; nested-only → `NOTFOUND`; empty dict and
`<dict/>`; `TYPE` for `<integer>`/`<true/>`/`<dict>` values; `EMPTY` for
`<string></string>`/`<string/>`; entities in value (`A&amp;B&#x4D;an` →
`A&BMan`), in key (`&#67;FBundleExecutable`), `&quot;/&lt;/&gt;`; bad entity,
surrogate and NUL numeric references → `MALFORMED`; CDATA in captured and in
skipped values; comments/PIs between elements; duplicate first-wins and
first-bad-type stays `TYPE`; leading/trailing spaces and UTF-8 preserved
verbatim; `>` inside an attribute value; unclosed/mismatched tags; trailing
junk → `MALFORMED` but trailing comment OK; missing `<plist>` wrapper;
`<array>` root; `<key/>` empty key skipped; deep nesting skip; `bplist00`
sniff → `E_BINARY`; UTF-16 BOM → `E_ENCODING`; UTF-8 BOM + valid doc;
too-small output buffer → `TOOBIG`; garbage/NUL/empty inputs → `MALFORMED`.

**Fuzz — clean.** 300 000 mutated copies of a valid plist (byte flips,
truncations, insertions, entity/tag metacharacters) plus periodic pure-random
blobs, under ASan+UBSan: no crash, no hang, output always NUL-terminated on
`OK`. Depth attack: 50 000 nested `<dict>`s in a skipped value returns
`MALFORMED` via the depth cap, no stack overflow.

**Resolver fixtures — all correct.** Good bundle; trailing-slash path;
bundle/executable names with spaces; symlinked executable (accepted);
non-executable binary (accepted, §3 #8); missing `Info.plist`; plain
directory; missing key; wrong-typed value; missing binary (diagnostic names
the file: `…/Contents/MacOS/Ghost: No such file or directory`);
`../evil`, `/bin/true`, `..` → `E_BAD_EXEC_NAME`; directory and fifo as the
binary → `E_BINARY_NOT_FILE`; `Info.plist` as a directory → `E_PLIST_READ`
(`EISDIR`); fifo `Info.plist` → `E_PLIST_READ`/`EINVAL` immediately (no
block); regular file and nonexistent path pass through untouched.

**Patched-`tl.c` integration — warning-free build, all modes exercised:**

```
$ ./tl info realfixtures/ArgsApp.app
file: realfixtures/ArgsApp.app/Contents/MacOS/ArgsApp
bundle: realfixtures/ArgsApp.app
arch: arm64 (cputype 0x100000c subtype 0)

$ ./tl-run realfixtures/ArgsApp.app one "two three"
argc=3
argv[0]=realfixtures/ArgsApp.app/Contents/MacOS/ArgsApp   ← not the .app dir
argv[1]=one
argv[2]=two three

$ ./tl-run bplisttest/BinApp.app        ← via §6.2 dispatch
Hello from arm64!

$ ./tl-run realfixtures/MissingBin.app  → exit 126, message §5.2
$ ./tl info  realfixtures/NoKey.app     → exit 126, message §5.2
$ ./tl-run <direct testdata/hello.arm64> → unchanged (pass-through)
$ ./tl imports <bundle>                  → works (resolves first)
```

## 8. Out of scope / follow-ups

- **Binary plist parsing proper** — the existing `plist_exec_bplist` helper
  stays behind the §6.2 dispatch; hardening it (incl. its UTF-16 `?`
  substitution) belongs to the binary-plist agent.
- **UTF-16/32 XML plists** — rejected with the `plutil` hint (§3 #9).
- **Framework/versioned bundles** (`.framework/Versions/A/…`,
  `Contents/Frameworks/*.framework`), **nested/helper bundles** and `.appex`
  extension points: point `tl` directly at such a directory only if it has
  the `Contents/Info.plist` + `Contents/MacOS/` shape this resolver expects.
  (By construction the same code would open an `.appex` given its path —
  untested.)
- **Other plist keys** — the parser API is generic over the key name, so a
  future agent can read `CFBundleName`, `LSMinimumSystemVersion`, etc. with
  the same one call; nothing here reads them.
- **Skipped-subtree validation depth** — entities inside skipped values are
  not validated (§4.3). If a future agent needs full-document validity, the
  skipper is the place to tighten, accepting the cost.
- **Case-insensitive volume variance** — on a case-insensitive APFS volume
  `contents/info.plist` may open via filesystem folding; on a
  case-sensitive volume resolution is exact. No case-variant probing is done.
- Inherited: a fifo/device passed as the *main* argument still reaches
  `load_file()`'s `fopen()` (pass-through, §3 #12) and can block there —
  pre-existing `tl.c` behavior, outside bundle scope.
