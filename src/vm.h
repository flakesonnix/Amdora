/* vm.h — guest VM window: fixed guest mappings on x86_64 macOS.
 *
 * Contract: TranslationLayer/agents/05-vm-memory.md (§ references below).
 * All guest memory lives in one contiguous host reservation; guest VA and
 * host VA differ by a bias (guest link bases such as 0x08048000/0x400000 are
 * below the minimum mappable address of a 64-bit macOS process, §1/§2).
 * Never cast a guest integer to a host pointer without tl_vm_guest_to_host().
 */
#ifndef TRANSLATIONLAYER_VM_H
#define TRANSLATIONLAYER_VM_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Guest protection/access bits (NOT host PROT_*). Spec §4.3, §7.1. */
#define TL_VM_PROT_NONE 0x0u
#define TL_VM_PROT_READ 0x1u
#define TL_VM_PROT_WRITE 0x2u
#define TL_VM_PROT_EXEC 0x4u
#define TL_VM_PROT_ALL (TL_VM_PROT_READ | TL_VM_PROT_WRITE | TL_VM_PROT_EXEC)

/* Spec §3: if set, tl_vm_create must place the window at exactly
 * preferred_base or fail with TL_VM_ERR_NOADDR (never MAP_FIXED-clobber).
 * Default (clear): relocated kernel-chosen base is allowed (bias != 0). */
#define TL_VM_REQUIRE_EXACT_BASE 0x1u

#define TL_VM_DEFAULT_STACK_SIZE ((size_t)8u << 20)   /* §5 */
#define TL_VM_MAX_STACK_SIZE ((size_t)256u << 20)     /* §5 */
#define TL_VM_DEFAULT_HEAP_MAX ((size_t)256u << 20)   /* §6 */
#define TL_VM_DEFAULT_HEAP_INITIAL ((size_t)1u << 20) /* §6 */
#define TL_VM_DEFAULT_MMAP_SIZE ((size_t)256u << 20)  /* §6 */

typedef enum TlVmStatus {
    TL_VM_OK = 0,
    TL_VM_ERR_INVAL,    /* bad config/arguments, stack > max, bad segment */
    TL_VM_ERR_NOMEM,    /* host mmap/mach_vm_allocate failed; heap/mmap full */
    TL_VM_ERR_NOADDR,   /* preferred/exact base unavailable (§3) */
    TL_VM_ERR_FAULT,    /* guest/host range outside window or region (§7) */
    TL_VM_ERR_PERM,     /* access exceeds region prot (§7.1) */
    TL_VM_ERR_OVERFLOW, /* address+length arithmetic wrapped (§7.1) */
    TL_VM_ERR_OS        /* underlying OS call failed; see errno/kern_return at call site */
} TlVmStatus;

typedef enum TlVmRegionKind {
    TL_VM_REGION_SEGMENT = 0,
    TL_VM_REGION_STACK,
    TL_VM_REGION_HEAP,
    TL_VM_REGION_MMAP,
    TL_VM_REGION_GUARD /* PROT_NONE reservation page; never translatable (§7.1) */
} TlVmRegionKind;

typedef struct TlVm TlVm; /* opaque; single VM lock, §7.4 */

typedef struct TlVmConfig {
    uint64_t preferred_base; /* guest_base: link-time lowest guest VA (§2) */
    uint64_t segment_span;   /* bytes reserved for segments/BSS from
                              * preferred_base; loader-computed, page-rounded
                              * internally. Must be > 0. (§2, §4) */
    uint64_t window_size;    /* 0 = derive segment_span+heap+mmap+stack+guards.
                              * Nonzero must be >= derived size. */
    uint32_t flags;          /* TL_VM_REQUIRE_EXACT_BASE etc. */
    size_t stack_size;       /* 0 = 8 MiB; valid: 64 KiB..256 MiB usable (§5) */
    size_t heap_max;         /* 0 = 256 MiB (§6) */
    size_t heap_initial;     /* 0 = 1 MiB; must be <= heap_max (§6) */
    size_t mmap_size;        /* 0 = 256 MiB guest-mmap partition (§6) */
} TlVmConfig;

/* Loader-described segment; fd borrowed (caller keeps it open while mapped).
 * fd < 0 = anonymous-only (pure BSS). prot uses TL_VM_PROT_*; RWX is split
 * internally and never left as a host RWX page (§4.3). */
typedef struct TlVmSegmentDesc {
    uint64_t vaddr;
    uint64_t offset; /* file offset; ignored if fd < 0 */
    uint64_t filesz;
    uint64_t memsz;  /* >= filesz */
    uint32_t prot;
    int fd;
} TlVmSegmentDesc;

/* Read-only snapshot of one region-table entry (§7.1). */
typedef struct TlVmRegion {
    uint64_t guest_start;
    uint64_t guest_end; /* exclusive */
    uintptr_t host_start;
    uint32_t prot; /* TL_VM_PROT_* as granted to the guest */
    TlVmRegionKind kind;
} TlVmRegion;

/* Host page size via sysconf(_SC_PAGESIZE) (§1). Never hard-code. */
size_t tl_vm_page_size(void);

/* Reserve the whole window (§3): Mach fixed allocation at preferred_base,
 * else kernel-chosen base (unless TL_VM_REQUIRE_EXACT_BASE). Call early,
 * before host threads/heavy allocation. On success *out owns the window. */
TlVmStatus tl_vm_create(const TlVmConfig *config, TlVm **out);
void tl_vm_destroy(TlVm *vm); /* NULL-safe; single munmap (§3, §8) */

/* Mapping (§4). Segments must be mapped in ascending vaddr order; all
 * ranges must lie in [guest_base, guest_base+segment_span). */
TlVmStatus tl_vm_map_segment(TlVm *vm, const TlVmSegmentDesc *seg);
TlVmStatus tl_vm_map_anon(TlVm *vm, uint64_t guest_addr, size_t size,
                          uint32_t prot);
TlVmStatus tl_vm_protect(TlVm *vm, uint64_t guest_addr, size_t size,
                         uint32_t prot); /* updates table + mprotect (§4.3) */

/* Heap arena / brk (§6). sbrk returns previous brk in *old_brk_out. */
TlVmStatus tl_vm_sbrk(TlVm *vm, intptr_t delta, uint64_t *old_brk_out);
uint64_t tl_vm_heap_base(const TlVm *vm);   /* guest VA */
uint64_t tl_vm_current_brk(const TlVm *vm); /* guest VA */

/* Guest mmap partition (§6): allocates guest VA (grows down), prot is
 * TL_VM_PROT_*; freed pages are remapped fresh-anon on reuse. */
TlVmStatus tl_vm_mmap_alloc(TlVm *vm, size_t size, uint32_t prot,
                            uint64_t *guest_out);
TlVmStatus tl_vm_mmap_free(TlVm *vm, uint64_t guest_addr, size_t size);

/* Stack (§5): usable range already committed by tl_vm_create.
 * tl_vm_stack_pointer = initial guest SP (page-aligned top of usable
 * stack; caller applies guest-ABI alignment/frame layout). */
uint64_t tl_vm_stack_pointer(const TlVm *vm);
uint64_t tl_vm_stack_bottom(const TlVm *vm); /* guest VA, lowest usable byte */

/* Translation — the safety boundary (§7). No direct guest-int casts. */
TlVmStatus tl_vm_guest_to_host(const TlVm *vm, uint64_t guest_addr,
                               size_t len, uint32_t need_prot,
                               void **host_out);
TlVmStatus tl_vm_host_to_guest(const TlVm *vm, const void *host_ptr,
                               size_t len, uint64_t *guest_out);

/* Snapshot the region containing guest_addr (§7.1); TL_VM_ERR_FAULT if none. */
TlVmStatus tl_vm_query_region(const TlVm *vm, uint64_t guest_addr,
                              TlVmRegion *out);

/* Classify a host fault address for SIGSEGV handling (§7.3): TL_VM_OK and
 * *kind_out set if fault_host_addr is inside the window (GUARD/TL_VM_REGION_*
 * tells caller stack-overflow vs guest fault); TL_VM_ERR_FAULT if outside
 * the window (real host bug — do not deliver to the guest). */
TlVmStatus tl_vm_classify_fault(const TlVm *vm, const void *fault_host_addr,
                                TlVmRegionKind *kind_out);

/* Bases. guest_base == config.preferred_base; host_base is the actual
 * reservation (§2). Internally translation always uses offset form:
 * host = host_base + (guest - guest_base). */
uint64_t tl_vm_guest_base(const TlVm *vm);
uintptr_t tl_vm_host_base(const TlVm *vm);

#ifdef __cplusplus
}
#endif

#endif /* TRANSLATIONLAYER_VM_H */
