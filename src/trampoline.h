#ifndef TRANSLATIONLAYER_TRAMPOLINE_H
#define TRANSLATIONLAYER_TRAMPOLINE_H

/*
 * trampoline.h -- guest stub/trampoline pages for imported functions.
 *
 * Contract (see agents/07-trampolines.md for the full design):
 *   - Every imported *function* symbol gets a 16-byte slot on a dedicated
 *     guest stub page. The slot's guest address IS the value the loader
 *     writes into the guest's GOT/stub bindings for that symbol.
 *   - The interpreter never relies on executing slot bytes: before each
 *     fetch it checks whether pc lies in the stub range. If it does, it
 *     dispatches (tl_trampoline_dispatch) instead of decoding.
 *   - Dispatch resolves the host function once (dlsym), marshals guest
 *     x0-x7 (+ x8, + a stack-arg window) into a host call through the
 *     assembly gate tl_host_call_gate(), writes the host x0 result
 *     (generic name: rax) back to guest x0, and sets pc = guest x30.
 *
 * FP/SIMD argument/return registers and structs-by-value layout
 * conversion are explicitly deferred in v1 (see flags below).
 */

#include <stdatomic.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <pthread.h>

#ifdef __cplusplus
extern "C" {
#endif

/* ------------------------------------------------------------------ */
/* Constants                                                          */
/* ------------------------------------------------------------------ */

#define TL_TRAMPOLINE_SLOT_SIZE 16u /* 4 AArch64 instructions per stub */

/* Cap is set by the BRK #imm16 defence-in-depth encoding in slot word 0. */
#define TL_TRAMPOLINE_MAX_ENTRIES 65535u

/*
 * Internal variadic tag: ASCII "ALALVE0".
 *
 * This is a TranslationLayer-internal marker only. Darwin arm64 has no
 * named ABI marker by this (or any) name; the real Darwin rule it stands
 * for is "every variadic argument goes on the stack in 8-byte slots"
 * (agents/07-trampolines.md section 6). A set marker in an entry means
 * "this symbol is variadic; use the variadic marshaling path".
 * The marker is never passed to the host callee in a register or on
 * the stack the callee reads.
 */
#define TL_MARKER_ALALVE0 0x00414C414C564530ULL /* "ALALVE0" */

#define TL_STACK_WINDOW_DEFAULT 256u  /* blind-copy window, signature unknown */
#define TL_STACK_WINDOW_VARIADIC 512u /* blind-copy window, known variadic   */
#define TL_STACK_WINDOW_MAX 4096u
#define TL_NFIXED_UNKNOWN 0xFFu

/* ------------------------------------------------------------------ */
/* Guest CPU state (owned by the interpreter, one instance per thread) */
/* ------------------------------------------------------------------ */

typedef struct TlCpu {
    uint64_t x[31]; /* x[0]..x[30]; x[29]=fp, x[30]=lr/return address */
    uint64_t sp;
    uint64_t pc;
} TlCpu;

#define TL_CPU_X0(cpu)  ((cpu)->x[0])  /* also the "rax" return slot */
#define TL_CPU_X8(cpu)  ((cpu)->x[8])  /* indirect-result pointer     */
#define TL_CPU_LR(cpu)  ((cpu)->x[30])

/* ------------------------------------------------------------------ */
/* Entries and table                                                  */
/* ------------------------------------------------------------------ */

typedef enum TlTrampolineState {
    TL_STATE_UNRESOLVED = 0,
    TL_STATE_RESOLVED = 1,
    TL_STATE_FAILED = 2
} TlTrampolineState;

typedef enum TlGuestOrigin {
    TL_ORIGIN_UNKNOWN = 0,
    TL_ORIGIN_DARWIN_AAPCS = 1,  /* Mach-O guest: variadic already on stack */
    TL_ORIGIN_SYSV_AAPCS64 = 2   /* ELF guest: variadic may be in registers */
} TlGuestOrigin;

enum {
    TL_FLAG_VARIADIC_ALALVE0 = 1u << 0, /* entry->variadic_marker applies */
    TL_FLAG_WEAK = 1u << 1,             /* unresolved weak import -> x0=0 */
    TL_FLAG_FP_SIMD_DEFERRED = 1u << 2, /* v0-v7 not marshaled in v1      */
    TL_FLAG_STRUCT_DEFERRED = 1u << 3   /* no by-value layout conversion  */
};

typedef struct TlTrampolineEntry {
    uint64_t guest_addr;          /* stub_base + index * SLOT_SIZE        */
    char *symbol;                 /* owned copy, as imported (may be "_x") */
    char *library;                /* owned copy, may be NULL if unknown   */
    _Atomic(void *) host_fn;      /* published resolved pointer, or NULL  */
    _Atomic int state;            /* TlTrampolineState, atomic publish    */
    uint32_t flags;               /* TL_FLAG_*; immutable after add()     */
    uint64_t variadic_marker;     /* TL_MARKER_ALALVE0 if variadic, else 0 */
    TlGuestOrigin origin;         /* guest ABI flavour for this entry     */
    uint8_t n_fixed_args;         /* variadic fixed-arg count, or UNKNOWN */
    size_t stack_bytes;           /* known stack-arg bytes, 0 = unknown   */
} TlTrampolineEntry;

typedef struct TlTrampolineTable {
    uintptr_t stub_base;          /* guest/host address of page(s)        */
    size_t stub_bytes;            /* total mapped RX bytes                */
    size_t page_size;             /* host page size at create time        */
    size_t capacity;              /* max entries (preallocated)           */
    size_t count;                 /* entries added; frozen before running */
    TlTrampolineEntry *entries;   /* capacity-sized array                 */
    pthread_mutex_t lock;         /* resolution only; never held on call  */
    uint64_t *guest_errno_ptr;    /* loader-bound guest errno slot, opt.  */
} TlTrampolineTable;

typedef enum TlDispatchResult {
    TL_DISPATCH_OK = 0,        /* host called; cpu->pc == old cpu->x[30] */
    TL_DISPATCH_NOT_STUB = 1,  /* pc not in stub range (caller bug)      */
    TL_DISPATCH_INVALID_PC = 2,/* pc in range but not slot-aligned       */
    TL_DISPATCH_UNRESOLVED = 3,/* no host symbol; fatal unless weak      */
    TL_DISPATCH_UNSUPPORTED = 4 /* e.g. unknown SysV variadic conversion */
} TlDispatchResult;

/* ------------------------------------------------------------------ */
/* Lifecycle                                                          */
/* ------------------------------------------------------------------ */

/*
 * Allocate stub_base..stub_base+stub_bytes RX (anonymous pages filled
 * with BRK/UDF trap words, see agents/07-trampolines.md section 2).
 * expected_imports is the exact imported-function count known at load
 * time; the pages are allocated once and never grown while running.
 * Returns NULL on allocation failure / count over the v1 cap.
 */
TlTrampolineTable *tl_trampoline_table_create(size_t expected_imports);

/* Capture loader-bound guest errno location (optional; may be NULL). */
void tl_trampoline_set_guest_errno(TlTrampolineTable *table,
                                   uint64_t *guest_errno_ptr);

/*
 * Register one imported function symbol. Returns its guest address
 * (stub_base + index*SLOT_SIZE), or 0 if the table is full.
 * Must be called only during load, before guest execution starts.
 * `symbol`/`library` are copied. One leading '_' and any '$' version
 * suffix are handled at resolution time, not stripped here.
 */
uint64_t tl_trampoline_add(TlTrampolineTable *table,
                           const char *library, const char *symbol,
                           uint32_t flags, TlGuestOrigin origin,
                           uint8_t n_fixed_args, size_t stack_bytes);

void tl_trampoline_table_destroy(TlTrampolineTable *table);

/* ------------------------------------------------------------------ */
/* Lookup                                                             */
/* ------------------------------------------------------------------ */

static inline uint64_t tl_trampoline_guest_addr(const TlTrampolineTable *table,
                                                size_t index) {
    return table->stub_base + (uint64_t)index * TL_TRAMPOLINE_SLOT_SIZE;
}

/*
 * 1 if pc is an aligned stub slot (*index Out set), 0 if pc is outside
 * the stub range, -1 if pc is inside the range but mid-slot.
 */
int tl_trampoline_lookup_pc(const TlTrampolineTable *table, uint64_t pc,
                            size_t *index_out);

/*
 * Bytes to copy from guest [sp] to the host outgoing stack area:
 * entry->stack_bytes if known, else the blind default (larger for
 * known variadic entries); rounded up to 16, capped at the max.
 */
static inline size_t tl_trampoline_stack_window_bytes(
    const TlTrampolineEntry *entry) {
    size_t n = entry->stack_bytes;
    if (n == 0)
        n = (entry->variadic_marker == TL_MARKER_ALALVE0)
                ? TL_STACK_WINDOW_VARIADIC
                : TL_STACK_WINDOW_DEFAULT;
    n = (n + 15u) & ~(size_t)15u;
    return n > TL_STACK_WINDOW_MAX ? TL_STACK_WINDOW_MAX : n;
}

/* ------------------------------------------------------------------ */
/* Resolution (thread-safe; see agents/07-trampolines.md section 5)   */
/* ------------------------------------------------------------------ */

/*
 * Return the cached host function pointer for an entry, resolving it
 * on first use via dlsym(RTLD_DEFAULT, name) (one leading '_' stripped,
 * '$...' suffix retried without it, then the entry's library via
 * dlopen if RTLD_DEFAULT missed). NULL if unresolvable (cached).
 */
void *tl_trampoline_resolve(TlTrampolineTable *table, size_t index);

/* Eagerly resolve every entry; returns the number that failed. */
int tl_trampoline_resolve_all(TlTrampolineTable *table);

/* ------------------------------------------------------------------ */
/* Host call gate + dispatch                                          */
/* ------------------------------------------------------------------ */

/*
 * Assembly gate (implemented in a follow-up trampoline.S; declared
 * here so the interpreter and tests can link against the contract):
 *
 *   - builds a 16-byte-aligned host outgoing stack area and copies
 *     tl_trampoline_stack_window_bytes(entry) bytes from guest [sp]
 *     (variadic SysV guests: registers x[n_fixed..7] are inserted as
 *     8-byte stack slots first -- see design doc section 6);
 *   - loads host x0-x7 and x8 from the guest state;
 *   - preserves the interpreter's host callee-saved registers;
 *   - calls host_fn with the host stack (never the guest stack);
 *   - returns host x0 (the `rax` value) to its C caller.
 * It keeps no state between calls and is reentrant. It never returns
 * if host_fn exits, aborts, or longjmps past it.
 */
uint64_t tl_host_call_gate(void *host_fn, TlCpu *cpu,
                           const TlTrampolineEntry *entry);

/*
 * Execute one stub hit:
 *   resolve -> tl_host_call_gate -> cpu->x[0] = host x0 (rax) ->
 *   cpu->pc = cpu->x[30].
 * Holds no lock across the host call. On unresolved weak imports
 * writes x[0]=0 and still continues at x[30]; on unresolved strong
 * imports returns TL_DISPATCH_UNRESOLVED without calling anything.
 */
TlDispatchResult tl_trampoline_dispatch(TlTrampolineTable *table,
                                        TlCpu *cpu, size_t index);

#ifdef __cplusplus
}
#endif

#endif /* TRANSLATIONLAYER_TRAMPOLINE_H */
