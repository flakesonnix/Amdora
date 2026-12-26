/*
 * macho.h -- Mach-O 64-bit parser for a user-mode translation loader.
 *
 * Target: arm64 / arm64e Mach-O 64 images (thin little-endian, or the arm64
 * slice of a fat / fat64 file) mapped by a loader running on Intel x86_64
 * macOS 15.  See TranslationLayer/agents/01-macho-parser.md for the full
 * specification this header implements.
 *
 * Design rules:
 *   - Header-only, allocation-free, reentrant.  All returned pointers borrow
 *     the caller's file buffer; nothing is copied except the small fixed
 *     command snapshots stored in tl_macho_image_t.
 *   - Every offset/size taken from the file is bounds- and overflow-checked
 *     before it is dereferenced (see tl_macho_parse()).
 *   - `TL_` prefix on every exported name so this header can be included
 *     alongside <mach-o/loader.h> / <mach-o/fat.h> without collisions.  The
 *     struct layouts are byte-identical to the system ones.
 *   - Thin slices are little-endian on disk (arm64 and x86_64 agree), so
 *     validated segment/section pointers may be cast once the buffer is
 *     8-byte aligned.  Fat headers are big-endian on disk on every host and
 *     are always decoded byte-by-byte below, never cast.
 *
 * Precondition: the buffer passed to tl_macho_parse(), and therefore every
 * fat slice offset inside a fat buffer, is at least 8-byte aligned and stays
 * alive and unmodified for as long as the tl_macho_image_t is in use.
 * mmap()ed files and slices at their on-disk alignment satisfy this.
 *
 * No state is kept between calls.  There is nothing to free.
 */
#ifndef TL_MACHO_H
#define TL_MACHO_H

#include <stddef.h>
#include <stdint.h>
#include <string.h>

/* `unused` keeps -Werror builds quiet when a translation unit includes
 * this header but calls only some of the helpers. */
#if defined(__clang__) || defined(__GNUC__)
#define TL_MACHO_API static inline __attribute__((unused))
#else
#define TL_MACHO_API static inline
#endif

/* ------------------------------------------------------------------ */
/* Page sizes                                                          */
/* ------------------------------------------------------------------ */

/* Guest (arm64 macOS) page size.  Linkers emit 16 KiB-aligned segments. */
#define TL_MACHO_GUEST_PAGE_SIZE UINT64_C(0x4000)
/* Smallest page size either side may use; congruence is checked at this. */
#define TL_MACHO_MIN_PAGE_SIZE   UINT64_C(0x1000)

/* ------------------------------------------------------------------ */
/* Magic numbers                                                       */
/*                                                                     */
/* All values below are the uint32 obtained by reading the first four  */
/* bytes of the file as little-endian -- which is how the parser sees  */
/* them on the little-endian x86_64 and arm64 hosts.  The byte        */
/* sequence on disk is listed because that is what a hex dump shows.  */
/* ------------------------------------------------------------------ */

#define TL_MH_MAGIC     UINT32_C(0xfeedface) /* CE FA ED FE: 32-bit thin  */
#define TL_MH_CIGAM     UINT32_C(0xcefaedfe) /* FE ED FA CE: 32-bit BE    */
#define TL_MH_MAGIC_64  UINT32_C(0xfeedfacf) /* CF FA ED FE: 64-bit thin  */
#define TL_MH_CIGAM_64  UINT32_C(0xcffaedfe) /* FE ED FA CF: 64-bit BE    */

/* Fat magics are stored big-endian, so a little-endian read of the bytes
 * CA FE BA BE yields 0xbebafeca.  Apple names that value FAT_CIGAM. */
#define TL_FAT_MAGIC    UINT32_C(0xcafebabe) /* canonical (BE) value      */
#define TL_FAT_CIGAM    UINT32_C(0xbebafeca) /* LE read of CA FE BA BE    */
#define TL_FAT_MAGIC_64 UINT32_C(0xcafebabf)
#define TL_FAT_CIGAM_64 UINT32_C(0xbfbafeca) /* LE read of CA FE BA BF    */

/* ------------------------------------------------------------------ */
/* CPU types                                                           */
/* ------------------------------------------------------------------ */

#define TL_CPU_TYPE_X86        INT32_C(7)
#define TL_CPU_TYPE_X86_64     INT32_C(0x01000007)
#define TL_CPU_TYPE_ARM        INT32_C(12)
#define TL_CPU_TYPE_ARM64      INT32_C(0x0100000c)
#define TL_CPU_ARCH_ABI64      INT32_C(0x01000000)

#define TL_CPU_SUBTYPE_ARM64_ALL INT32_C(0)
#define TL_CPU_SUBTYPE_ARM64_V8  INT32_C(1)
#define TL_CPU_SUBTYPE_ARM64E    INT32_C(2)

/* cpusubtype = base subtype (low 24 bits) | capability flags (top byte).
 * Real arm64e slices carry e.g. 0x80000002: base 2 plus PTRAUTH_ABI. */
#define TL_CPU_SUBTYPE_MASK          UINT32_C(0xff000000)
#define TL_CPU_SUBTYPE_LIB64         UINT32_C(0x80000000)
#define TL_CPU_SUBTYPE_PTRAUTH_ABI   UINT32_C(0x80000000)
#define TL_CPU_SUBTYPE_PTR_AUTH_MASK UINT32_C(0x0f000000)

/* Sentinel for "any arm64 subtype" in tl_macho_fat_select_arm64(). */
#define TL_MACHO_SUBTYPE_ANY   INT32_C(0x7fffffff)

/* ------------------------------------------------------------------ */
/* File types (mach_header.filetype)                                   */
/* ------------------------------------------------------------------ */

#define TL_MH_OBJECT   UINT32_C(0x1)
#define TL_MH_EXECUTE  UINT32_C(0x2)
#define TL_MH_DYLIB    UINT32_C(0x6)
#define TL_MH_DYLINKER UINT32_C(0x7)
#define TL_MH_BUNDLE   UINT32_C(0x8)

/* ------------------------------------------------------------------ */
/* Load commands                                                       */
/* ------------------------------------------------------------------ */

#define TL_LC_REQ_DYLD             UINT32_C(0x80000000)
#define TL_LC_SEGMENT              UINT32_C(0x1)
#define TL_LC_LOAD_DYLIB           UINT32_C(0xc)
#define TL_LC_ID_DYLIB             UINT32_C(0xd)
#define TL_LC_LOAD_WEAK_DYLIB      (UINT32_C(0x18) | TL_LC_REQ_DYLD)
#define TL_LC_SEGMENT_64           UINT32_C(0x19)
#define TL_LC_UUID                 UINT32_C(0x1b)
#define TL_LC_RPATH                (UINT32_C(0x1c) | TL_LC_REQ_DYLD)
#define TL_LC_CODE_SIGNATURE       UINT32_C(0x1d)
#define TL_LC_REEXPORT_DYLIB       (UINT32_C(0x1f) | TL_LC_REQ_DYLD)
#define TL_LC_LAZY_LOAD_DYLIB      UINT32_C(0x20)
#define TL_LC_DYLD_INFO            UINT32_C(0x22)
#define TL_LC_DYLD_INFO_ONLY       (UINT32_C(0x22) | TL_LC_REQ_DYLD)
#define TL_LC_LOAD_UPWARD_DYLIB    (UINT32_C(0x23) | TL_LC_REQ_DYLD)
#define TL_LC_FUNCTION_STARTS      UINT32_C(0x26)
#define TL_LC_MAIN                 (UINT32_C(0x28) | TL_LC_REQ_DYLD)
#define TL_LC_DATA_IN_CODE         UINT32_C(0x29)
#define TL_LC_ENCRYPTION_INFO_64   UINT32_C(0x2c)
#define TL_LC_DYLD_EXPORTS_TRIE    (UINT32_C(0x33) | TL_LC_REQ_DYLD)
#define TL_LC_DYLD_CHAINED_FIXUPS  (UINT32_C(0x34) | TL_LC_REQ_DYLD)
#define TL_LC_FILESET_ENTRY        (UINT32_C(0x35) | TL_LC_REQ_DYLD)

/* Marker distinguishing the macOS 15 alternate LC_LOAD_DYLIB encoding
 * (struct dylib_use_command, 28-byte header) from the classic
 * struct dylib_command (24-byte header).  See section 10 of the spec. */
#define TL_DYLIB_USE_MARKER        UINT32_C(0x1a741800)
#define TL_DYLIB_USE_WEAK_LINK     UINT32_C(0x01)
#define TL_DYLIB_USE_REEXPORT      UINT32_C(0x02)
#define TL_DYLIB_USE_UPWARD        UINT32_C(0x04)

/* VM protections as stored in segment_command_64.{maxprot,initprot}. */
#define TL_VM_PROT_READ            INT32_C(0x1)
#define TL_VM_PROT_WRITE           INT32_C(0x2)
#define TL_VM_PROT_EXECUTE         INT32_C(0x4)

/* Segment flags (segment_command_64.flags). */
#define TL_SG_HIGHVM               UINT32_C(0x1)
#define TL_SG_NORELOC              UINT32_C(0x4)
#define TL_SG_READ_ONLY            UINT32_C(0x10) /* RO after fixups */

/* Section types: the low byte of section_64.flags. */
#define TL_S_REGULAR               UINT32_C(0x0)
#define TL_S_ZEROFILL              UINT32_C(0x1)  /* no file bytes        */
#define TL_S_GB_ZEROFILL           UINT32_C(0xc)  /* no file bytes, >4 GiB */
#define TL_S_THREAD_LOCAL_ZEROFILL UINT32_C(0x12) /* no file bytes        */
#define TL_SECTION_TYPE_MASK       UINT32_C(0xff)

/* Well-known segment names (segname, 16 bytes, NUL-padded, may not be
 * NUL-terminated when exactly 16 bytes long -- none of these are). */
#define TL_SEG_PAGEZERO     "__PAGEZERO"
#define TL_SEG_TEXT         "__TEXT"
#define TL_SEG_DATA         "__DATA"
#define TL_SEG_DATA_CONST   "__DATA_CONST"
#define TL_SEG_DATA_DIRTY   "__DATA_DIRTY"
#define TL_SEG_LINKEDIT     "__LINKEDIT"
#define TL_SEG_CONST        "__CONST"

/* ------------------------------------------------------------------ */
/* On-disk layouts (little-endian thin slice; fat is big-endian)       */
/* ------------------------------------------------------------------ */

typedef struct {
    uint32_t magic;        /* TL_MH_MAGIC_64 */
    int32_t  cputype;      /* TL_CPU_TYPE_ARM64 */
    int32_t  cpusubtype;   /* e.g. TL_CPU_SUBTYPE_ARM64E */
    uint32_t filetype;     /* TL_MH_EXECUTE, TL_MH_DYLIB, ... */
    uint32_t ncmds;        /* number of load commands */
    uint32_t sizeofcmds;   /* total bytes of load commands */
    uint32_t flags;        /* TL_MH_* flags; loader policy, not parsed */
    uint32_t reserved;     /* 64-bit only; must be present, ignore value */
} tl_mach_header_64_t;

typedef struct {
    uint32_t cmd;          /* TL_LC_SEGMENT_64 */
    uint32_t cmdsize;      /* 72 + nsects * sizeof(tl_section_64_t) */
    char     segname[16];
    uint64_t vmaddr;       /* preferred virtual address */
    uint64_t vmsize;       /* bytes reserved in memory (>= filesize) */
    uint64_t fileoff;      /* offset in file (in this slice) */
    uint64_t filesize;     /* bytes backed by the file */
    int32_t  maxprot;
    int32_t  initprot;     /* TL_VM_PROT_* at map time */
    uint32_t nsects;
    uint32_t flags;
} tl_segment_command_64_t;

typedef struct {
    char     sectname[16];
    char     segname[16];
    uint64_t addr;
    uint64_t size;
    uint32_t offset;       /* file offset; meaningless for *_ZEROFILL */
    uint32_t align;        /* alignment as a power of two (log2) */
    uint32_t reloff;
    uint32_t nreloc;
    uint32_t flags;        /* (type = flags & 0xff) | attributes */
    uint32_t reserved1;
    uint32_t reserved2;
    uint32_t reserved3;
} tl_section_64_t;

typedef struct {
    uint32_t cmd;          /* TL_LC_DYLD_INFO or TL_LC_DYLD_INFO_ONLY */
    uint32_t cmdsize;      /* 48 */
    uint32_t rebase_off,     rebase_size;     /* file offsets in slice */
    uint32_t bind_off,       bind_size;
    uint32_t weak_bind_off,  weak_bind_size;
    uint32_t lazy_bind_off,  lazy_bind_size;
    uint32_t export_off,     export_size;
} tl_dyld_info_command_t;

typedef struct {
    uint32_t cmd;          /* TL_LC_MAIN */
    uint32_t cmdsize;      /* 24 */
    uint64_t entryoff;     /* file offset of the entry point */
    uint64_t stacksize;    /* 0 = loader default */
} tl_entry_point_command_t;

typedef struct {
    uint32_t cmd;          /* TL_LC_UUID */
    uint32_t cmdsize;      /* 24 */
    uint8_t  uuid[16];
} tl_uuid_command_t;

/* Classic dylib reference.  The install name is *not* a fixed field: it is
 * a NUL-terminated string at byte offset `dylib.name.offset` from the start
 * of this command, inside cmdsize bytes. */
typedef struct {
    uint32_t cmd;
    uint32_t cmdsize;      /* includes the name string and its padding */
    uint32_t nameoff;      /* lc_str offset, from start of command */
    uint32_t timestamp;
    uint32_t current_version;
    uint32_t compatibility_version;
} tl_dylib_command_t;

/* Generic (__LINKEDIT-relative) blob pointer: LC_CODE_SIGNATURE,
 * LC_FUNCTION_STARTS, LC_DATA_IN_CODE, LC_DYLD_EXPORTS_TRIE,
 * LC_DYLD_CHAINED_FIXUPS.  dataoff is a file offset in this slice. */
typedef struct {
    uint32_t cmd;
    uint32_t cmdsize;      /* 16 */
    uint32_t dataoff;
    uint32_t datasize;
} tl_linkedit_data_command_t;

typedef struct {
    uint32_t cmd;          /* TL_LC_ENCRYPTION_INFO_64 */
    uint32_t cmdsize;      /* 24 */
    uint32_t cryptoff;
    uint32_t cryptsize;
    uint32_t cryptid;      /* 0 = not encrypted; != 0 needs decryption */
    uint32_t pad;
} tl_encryption_info_64_t;

typedef struct {
    uint32_t cmd;
    uint32_t cmdsize;
} tl_load_command_t;

/* Fat headers: big-endian on disk, on every host.  Never cast; decode
 * with tl_macho_rd_be32()/tl_macho_rd_be64(). */
typedef struct {
    uint32_t magic;        /* TL_FAT_MAGIC or TL_FAT_MAGIC_64 (BE value) */
    uint32_t nfat_arch;
} tl_fat_header_t;

typedef struct {
    int32_t  cputype;
    int32_t  cpusubtype;
    uint32_t offset;
    uint32_t size;
    uint32_t align;        /* slice alignment as a power of two (log2) */
} tl_fat_arch_t;

typedef struct {
    int32_t  cputype;
    int32_t  cpusubtype;
    uint64_t offset;
    uint64_t size;
    uint32_t align;
    uint32_t reserved;
} tl_fat_arch_64_t;

_Static_assert(sizeof(tl_mach_header_64_t) == 32, "mach_header_64 is 32 bytes");
_Static_assert(sizeof(tl_segment_command_64_t) == 72, "segment_command_64 is 72 bytes");
_Static_assert(sizeof(tl_section_64_t) == 80, "section_64 is 80 bytes");
_Static_assert(sizeof(tl_dyld_info_command_t) == 48, "dyld_info_command is 48 bytes");
_Static_assert(sizeof(tl_entry_point_command_t) == 24, "entry_point_command is 24 bytes");
_Static_assert(sizeof(tl_uuid_command_t) == 24, "uuid_command is 24 bytes");
_Static_assert(sizeof(tl_dylib_command_t) == 24, "dylib_command is 24 bytes");
_Static_assert(sizeof(tl_linkedit_data_command_t) == 16, "linkedit_data_command is 16 bytes");
_Static_assert(sizeof(tl_encryption_info_64_t) == 24, "encryption_info_64 is 24 bytes");
_Static_assert(sizeof(tl_fat_header_t) == 8, "fat_header is 8 bytes");
_Static_assert(sizeof(tl_fat_arch_t) == 20, "fat_arch is 20 bytes");
_Static_assert(sizeof(tl_fat_arch_64_t) == 32, "fat_arch_64 is 32 bytes");

/* ------------------------------------------------------------------ */
/* Status codes                                                        */
/* ------------------------------------------------------------------ */

typedef enum {
    TL_MACHO_OK = 0,
    TL_MACHO_E_INVAL = -1,       /* NULL argument / empty buffer */
    TL_MACHO_E_TRUNCATED = -2,   /* buffer ends before a claimed structure */
    TL_MACHO_E_MAGIC = -3,       /* not Mach-O at all */
    TL_MACHO_E_BYTESWAP = -4,    /* big-endian thin image; unsupported */
    TL_MACHO_E_UNSUPPORTED32 = -5, /* 32-bit Mach-O; unsupported */
    TL_MACHO_E_FAT = -6,         /* fat file given to the thin parser */
    TL_MACHO_E_CPU = -7,         /* slice is not arm64 */
    TL_MACHO_E_CMDS = -8,        /* load-command walk is malformed */
    TL_MACHO_E_OVERFLOW = -9,    /* offset+size wraps */
    TL_MACHO_E_RANGE = -10,      /* claimed file/vm range is outside image */
    TL_MACHO_E_DUP = -11,        /* duplicated singleton command */
    TL_MACHO_E_NOENTRY = -12,    /* MH_EXECUTE without LC_MAIN */
    TL_MACHO_E_ZEROFILL = -13,   /* address is in a zero-fill tail */
    TL_MACHO_E_NOTFOUND = -14    /* no arm64 slice / segment / section */
} tl_macho_status_t;

TL_MACHO_API const char *tl_macho_strerror(tl_macho_status_t st)
{
    switch (st) {
    case TL_MACHO_OK:              return "ok";
    case TL_MACHO_E_INVAL:         return "invalid argument";
    case TL_MACHO_E_TRUNCATED:     return "truncated file";
    case TL_MACHO_E_MAGIC:         return "not a Mach-O file";
    case TL_MACHO_E_BYTESWAP:      return "byte-swapped Mach-O unsupported";
    case TL_MACHO_E_UNSUPPORTED32: return "32-bit Mach-O unsupported";
    case TL_MACHO_E_FAT:           return "fat file: select a slice first";
    case TL_MACHO_E_CPU:           return "not an arm64 image";
    case TL_MACHO_E_CMDS:          return "malformed load commands";
    case TL_MACHO_E_OVERFLOW:      return "address/size overflow";
    case TL_MACHO_E_RANGE:         return "range outside image";
    case TL_MACHO_E_DUP:           return "duplicate load command";
    case TL_MACHO_E_NOENTRY:       return "MH_EXECUTE without LC_MAIN";
    case TL_MACHO_E_ZEROFILL:      return "address is zero-fill, no file bytes";
    case TL_MACHO_E_NOTFOUND:      return "not found";
    }
    return "unknown error";
}

/* ------------------------------------------------------------------ */
/* Byte / arithmetic helpers (host-endianness independent)             */
/* ------------------------------------------------------------------ */

TL_MACHO_API uint32_t tl_macho_rd_le32(const uint8_t *p)
{
    return (uint32_t)p[0] | ((uint32_t)p[1] << 8) |
           ((uint32_t)p[2] << 16) | ((uint32_t)p[3] << 24);
}

TL_MACHO_API uint64_t tl_macho_rd_le64(const uint8_t *p)
{
    return (uint64_t)tl_macho_rd_le32(p) |
           ((uint64_t)tl_macho_rd_le32(p + 4) << 32);
}

TL_MACHO_API uint32_t tl_macho_rd_be32(const uint8_t *p)
{
    return ((uint32_t)p[0] << 24) | ((uint32_t)p[1] << 16) |
           ((uint32_t)p[2] << 8) | (uint32_t)p[3];
}

TL_MACHO_API uint64_t tl_macho_rd_be64(const uint8_t *p)
{
    return ((uint64_t)tl_macho_rd_be32(p) << 32) |
           (uint64_t)tl_macho_rd_be32(p + 4);
}

/* True iff [off, off+size) lies inside a buffer of `total` bytes. */
TL_MACHO_API int tl_macho_range_ok(uint64_t off, uint64_t size, uint64_t total)
{
    return off <= total && size <= total - off;
}

TL_MACHO_API int tl_macho_add_overflows(uint64_t a, uint64_t b)
{
    return b > UINT64_MAX - a;
}

/* alignment must be a power of two.  Returns 0 on overflow. */
TL_MACHO_API tl_macho_status_t tl_macho_align_up_u64(uint64_t value,
                                                      uint64_t alignment,
                                                      uint64_t *out)
{
    uint64_t rem;
    if (out == NULL || alignment == 0 || (alignment & (alignment - 1)) != 0)
        return TL_MACHO_E_INVAL;
    rem = value % alignment;
    if (rem == 0) {
        *out = value;
        return TL_MACHO_OK;
    }
    if (tl_macho_add_overflows(value, alignment - rem))
        return TL_MACHO_E_OVERFLOW;
    *out = value + (alignment - rem);
    return TL_MACHO_OK;
}

TL_MACHO_API tl_macho_status_t tl_macho_align_down_u64(uint64_t value,
                                                        uint64_t alignment,
                                                        uint64_t *out)
{
    if (out == NULL || alignment == 0 || (alignment & (alignment - 1)) != 0)
        return TL_MACHO_E_INVAL;
    *out = value & ~(alignment - 1);
    return TL_MACHO_OK;
}

/* Segment/section names are 16 bytes, NUL-padded, and not necessarily
 * NUL-terminated if exactly 16 bytes long.  Never use strcmp on them. */
TL_MACHO_API int tl_macho_name_equals(const char name16[16], const char *name)
{
    size_t len, i;
    if (name16 == NULL || name == NULL)
        return 0;
    len = strlen(name);
    if (len > 16)
        return 0;
    for (i = 0; i < len; i++)
        if (name16[i] != name[i])
            return 0;
    return len == 16 || name16[len] == '\0';
}

/* Copy a 16-byte name into a NUL-terminated 17-byte buffer for logging. */
TL_MACHO_API void tl_macho_format_name(const char name16[16], char out17[17])
{
    size_t i;
    for (i = 0; i < 16 && name16[i] != '\0'; i++)
        out17[i] = name16[i];
    out17[i] = '\0';
}

/* Base subtype with capability bits (top byte) stripped.  All subtype
 * matching in this header is done on the base value; the raw field is
 * always preserved in img->cpusubtype / slice.cpusubtype. */
TL_MACHO_API int32_t tl_macho_subtype_base(int32_t subtype)
{
    return (int32_t)((uint32_t)subtype & ~TL_CPU_SUBTYPE_MASK);
}

TL_MACHO_API int tl_macho_has_ptrauth_abi(int32_t subtype)
{
    return ((uint32_t)subtype & TL_CPU_SUBTYPE_PTRAUTH_ABI) != 0;
}

/* ------------------------------------------------------------------ */
/* Probe + fat slice selection                                         */
/* ------------------------------------------------------------------ */

typedef enum {
    TL_MACHO_KIND_UNKNOWN = 0,
    TL_MACHO_KIND_THIN_64,
    TL_MACHO_KIND_FAT32,
    TL_MACHO_KIND_FAT64
} tl_macho_kind_t;

TL_MACHO_API tl_macho_status_t tl_macho_probe(const uint8_t *data, size_t size,
                                               tl_macho_kind_t *out_kind)
{
    uint32_t magic;
    if (data == NULL || out_kind == NULL)
        return TL_MACHO_E_INVAL;
    *out_kind = TL_MACHO_KIND_UNKNOWN;
    if (size < 4)
        return TL_MACHO_E_TRUNCATED;
    magic = tl_macho_rd_le32(data);
    switch (magic) {
    case TL_MH_MAGIC_64:  *out_kind = TL_MACHO_KIND_THIN_64;  return TL_MACHO_OK;
    case TL_FAT_CIGAM:    *out_kind = TL_MACHO_KIND_FAT32;    return TL_MACHO_OK;
    case TL_FAT_CIGAM_64: *out_kind = TL_MACHO_KIND_FAT64;    return TL_MACHO_OK;
    case TL_MH_CIGAM_64:  return TL_MACHO_E_BYTESWAP;
    case TL_MH_MAGIC:
    case TL_MH_CIGAM:     return TL_MACHO_E_UNSUPPORTED32;
    default:              return TL_MACHO_E_MAGIC;
    }
}

typedef struct {
    const uint8_t *base;       /* borrowed pointer into the fat buffer */
    size_t         size;       /* slice size in bytes */
    uint64_t       file_offset;/* slice offset within the fat buffer */
    int32_t        cputype;
    int32_t        cpusubtype;
    uint32_t       align_pow2; /* log2 of the slice's file alignment */
    int            is_fat64;
} tl_macho_slice_t;

TL_MACHO_API tl_macho_status_t tl_macho_fat_entry(const uint8_t *data,
                                                   size_t size, int is64,
                                                   uint32_t index,
                                                   tl_macho_slice_t *out)
{
    uint64_t ent_off;
    if (data == NULL || out == NULL || size < 8)
        return TL_MACHO_E_INVAL;
    ent_off = 8 + (uint64_t)index * (is64 ? sizeof(tl_fat_arch_64_t)
                                          : sizeof(tl_fat_arch_t));
    if (!tl_macho_range_ok(ent_off, is64 ? 32 : 20, size))
        return TL_MACHO_E_TRUNCATED;
    memset(out, 0, sizeof(*out));
    out->is_fat64 = is64;
    out->cputype = (int32_t)tl_macho_rd_be32(data + ent_off + 0);
    out->cpusubtype = (int32_t)tl_macho_rd_be32(data + ent_off + 4);
    if (is64) {
        out->file_offset = tl_macho_rd_be64(data + ent_off + 8);
        out->size = (size_t)tl_macho_rd_be64(data + ent_off + 16);
        out->align_pow2 = tl_macho_rd_be32(data + ent_off + 24);
    } else {
        out->file_offset = tl_macho_rd_be32(data + ent_off + 8);
        out->size = tl_macho_rd_be32(data + ent_off + 12);
        out->align_pow2 = tl_macho_rd_be32(data + ent_off + 16);
    }
    out->base = data + out->file_offset;
    return TL_MACHO_OK;
}

/*
 * Pick an arm64 slice out of a fat/fat64 buffer.
 *
 * want_subtype is a *base* subtype (0/1/2, capability bits are masked
 * off both sides by tl_macho_subtype_base()).  With TL_MACHO_SUBTYPE_ANY
 * the preference order is
 * CPU_SUBTYPE_ARM64_ALL, then ARM64_V8, then ARM64E, then any other arm64
 * subtype.  Plain arm64 is preferred because a first-cut translator does
 * not yet have to emulate pointer-authentication signed pointers; callers
 * that do support arm64e should pass TL_CPU_SUBTYPE_ARM64E explicitly.
 * The chosen subtype is returned in out->cpusubtype so the caller can
 * enforce that policy itself.  Entries whose claimed slice falls outside
 * the buffer are skipped.
 */
TL_MACHO_API tl_macho_status_t tl_macho_fat_select_arm64(const uint8_t *data,
                                                          size_t size,
                                                          int32_t want_subtype,
                                                          tl_macho_slice_t *out)
{
    tl_macho_kind_t kind;
    tl_macho_status_t st;
    uint32_t nfat, i;
    int is64, pass;
    static const int32_t preference[3] = {
        TL_CPU_SUBTYPE_ARM64_ALL, TL_CPU_SUBTYPE_ARM64_V8, TL_CPU_SUBTYPE_ARM64E
    };

    if (data == NULL || out == NULL)
        return TL_MACHO_E_INVAL;
    st = tl_macho_probe(data, size, &kind);
    if (st != TL_MACHO_OK)
        return st;
    if (kind != TL_MACHO_KIND_FAT32 && kind != TL_MACHO_KIND_FAT64)
        return TL_MACHO_E_MAGIC;
    is64 = (kind == TL_MACHO_KIND_FAT64);
    nfat = tl_macho_rd_be32(data + 4);
    if (nfat == 0)
        return TL_MACHO_E_NOTFOUND;
    /* The whole arch table must fit before any entry is trusted. */
    if (!tl_macho_range_ok(8, (uint64_t)nfat * (is64 ? 32u : 20u), size))
        return TL_MACHO_E_TRUNCATED;

    /*
     * Four passes.  With an explicit want_subtype only pass 0 can match.
     * With TL_MACHO_SUBTYPE_ANY the passes try, in order: ALL, V8, E, then
     * any remaining arm64 subtype.  File order breaks ties within a pass.
     */
    for (pass = 0; pass < 4; pass++) {
        for (i = 0; i < nfat; i++) {
            tl_macho_slice_t cand;
            st = tl_macho_fat_entry(data, size, is64, i, &cand);
            if (st != TL_MACHO_OK)
                continue;
            if (cand.cputype != TL_CPU_TYPE_ARM64)
                continue;
            if (!tl_macho_range_ok(cand.file_offset, cand.size, size))
                continue;
            if (cand.size < sizeof(tl_mach_header_64_t))
                continue;
            if (cand.align_pow2 > 63)
                continue; /* not a usable slice alignment */
            if (want_subtype != TL_MACHO_SUBTYPE_ANY) {
                if (pass != 0 ||
                    tl_macho_subtype_base(cand.cpusubtype) !=
                        tl_macho_subtype_base(want_subtype))
                    continue;
            } else if (pass < 3) {
                if (tl_macho_subtype_base(cand.cpusubtype) != preference[pass])
                    continue;
            } /* pass 3: any arm64 subtype */
            *out = cand;
            return TL_MACHO_OK;
        }
    }
    return TL_MACHO_E_NOTFOUND;
}

/* ------------------------------------------------------------------ */
/* Parsed image                                                        */
/* ------------------------------------------------------------------ */

typedef struct {
    const uint8_t *file;          /* thin slice base (borrowed) */
    size_t         file_size;
    const tl_mach_header_64_t *hdr;

    int32_t  cputype;
    int32_t  cpusubtype;
    uint32_t filetype;
    uint32_t flags;
    uint32_t ncmds;
    uint32_t sizeofcmds;

    uint32_t segment_count;
    uint32_t section_count;

    /* LC_MAIN (exec entry).  entry_vmaddr is the *preferred* load address
     * of the entry point: __TEXT.vmaddr + (entryoff - __TEXT.fileoff).
     * Add the loader's slide to get the runtime address. */
    int      has_entry;
    uint64_t entry_fileoff;
    uint64_t entry_vmaddr;
    uint64_t stacksize;

    /* LC_DYLD_INFO / LC_DYLD_INFO_ONLY (classic bind/rebase streams). */
    int                     has_dyld_info;
    tl_dyld_info_command_t  dyld_info;

    /* Modern __LINKEDIT blobs.  Present on current arm64 binaries, often
     * instead of (not in addition to meaningful) dyld_info streams. */
    int                        has_chained_fixups;
    tl_linkedit_data_command_t chained_fixups; /* LC_DYLD_CHAINED_FIXUPS */
    int                        has_exports_trie;
    tl_linkedit_data_command_t exports_trie;   /* LC_DYLD_EXPORTS_TRIE */
    int                        has_code_signature;
    tl_linkedit_data_command_t code_signature; /* LC_CODE_SIGNATURE */

    int     has_uuid;
    uint8_t uuid[16];

    int      has_encryption;
    uint32_t cryptoff, cryptsize, cryptid; /* cryptid != 0: encrypted */
} tl_macho_image_t;

typedef struct {
    const tl_segment_command_64_t *cmd;       /* into the file buffer */
    const tl_section_64_t         *sections;  /* cmd + 1, `nsects` entries */
} tl_segment_view_t;

typedef struct {
    const char *name;            /* into the file buffer, NUL-terminated */
    size_t      name_len;        /* bytes excluding the NUL */
    uint32_t    cmd;             /* LC_LOAD_DYLIB, LC_LOAD_WEAK_DYLIB, ... */
    uint32_t    timestamp;       /* 0 for the LC_LOAD_DYLIB use encoding */
    uint32_t    current_version;
    uint32_t    compatibility_version;
    uint32_t    use_flags;       /* DYLIB_USE_*; 0 for the classic encoding */
    int         is_use_encoding; /* macOS 15 dylib_use_command form */
} tl_dylib_view_t;

/* --- segment / section access --------------------------------------- */

/* index is the ordinal among LC_SEGMENT_64 commands, in file order. */
TL_MACHO_API tl_macho_status_t tl_macho_segment_at(const tl_macho_image_t *img,
                                                    uint32_t index,
                                                    tl_segment_view_t *out)
{
    uint32_t off, remaining, i, seen = 0;
    if (img == NULL || img->file == NULL || out == NULL)
        return TL_MACHO_E_INVAL;
    off = (uint32_t)sizeof(tl_mach_header_64_t);
    remaining = img->sizeofcmds;
    for (i = 0; i < img->ncmds; i++) {
        uint32_t cmd, cmdsize;
        if (remaining < 8)
            return TL_MACHO_E_CMDS;
        cmd = tl_macho_rd_le32(img->file + off);
        cmdsize = tl_macho_rd_le32(img->file + off + 4);
        if (cmdsize < 8 || cmdsize > remaining)
            return TL_MACHO_E_CMDS;
        if (cmd == TL_LC_SEGMENT_64) {
            const tl_segment_command_64_t *seg;
            if (cmdsize < sizeof(tl_segment_command_64_t))
                return TL_MACHO_E_CMDS;
            if (seen == index) {
                seg = (const tl_segment_command_64_t *)(const void *)(img->file + off);
                out->cmd = seg;
                out->sections = (const tl_section_64_t *)(const void *)(seg + 1);
                return TL_MACHO_OK;
            }
            seen++;
        }
        off += cmdsize;
        remaining -= cmdsize;
    }
    return TL_MACHO_E_NOTFOUND;
}

TL_MACHO_API tl_macho_status_t tl_macho_find_segment(const tl_macho_image_t *img,
                                                      const char *segname,
                                                      tl_segment_view_t *out)
{
    uint32_t i;
    if (img == NULL || segname == NULL || out == NULL)
        return TL_MACHO_E_INVAL;
    for (i = 0; i < img->segment_count; i++) {
        tl_segment_view_t v;
        tl_macho_status_t st = tl_macho_segment_at(img, i, &v);
        if (st != TL_MACHO_OK)
            return st;
        if (tl_macho_name_equals(v.cmd->segname, segname)) {
            *out = v;
            return TL_MACHO_OK;
        }
    }
    return TL_MACHO_E_NOTFOUND;
}

TL_MACHO_API tl_macho_status_t tl_macho_section_at(const tl_segment_view_t *seg,
                                                    uint32_t index,
                                                    const tl_section_64_t **out)
{
    if (seg == NULL || seg->cmd == NULL || seg->sections == NULL || out == NULL)
        return TL_MACHO_E_INVAL;
    if (index >= seg->cmd->nsects)
        return TL_MACHO_E_NOTFOUND;
    *out = &seg->sections[index];
    return TL_MACHO_OK;
}

/* segname may be NULL to match any segment. */
TL_MACHO_API tl_macho_status_t tl_macho_find_section(const tl_macho_image_t *img,
                                                      const char *segname,
                                                      const char *sectname,
                                                      const tl_section_64_t **out_section,
                                                      tl_segment_view_t *out_segment)
{
    uint32_t i, j;
    if (img == NULL || sectname == NULL || out_section == NULL)
        return TL_MACHO_E_INVAL;
    for (i = 0; i < img->segment_count; i++) {
        tl_segment_view_t v;
        tl_macho_status_t st = tl_macho_segment_at(img, i, &v);
        if (st != TL_MACHO_OK)
            return st;
        if (segname != NULL && !tl_macho_name_equals(v.cmd->segname, segname))
            continue;
        for (j = 0; j < v.cmd->nsects; j++) {
            const tl_section_64_t *sec = &v.sections[j];
            if (tl_macho_name_equals(sec->sectname, sectname) &&
                (segname == NULL || tl_macho_name_equals(sec->segname, segname))) {
                *out_section = sec;
                if (out_segment != NULL)
                    *out_segment = v;
                return TL_MACHO_OK;
            }
        }
    }
    return TL_MACHO_E_NOTFOUND;
}

/* --- file offset <-> preferred vmaddr -------------------------------- */

TL_MACHO_API tl_macho_status_t tl_macho_fileoff_to_vmaddr(const tl_macho_image_t *img,
                                                           uint64_t fileoff,
                                                           uint64_t *out_vmaddr)
{
    uint32_t i;
    if (img == NULL || out_vmaddr == NULL)
        return TL_MACHO_E_INVAL;
    for (i = 0; i < img->segment_count; i++) {
        tl_segment_view_t v;
        tl_macho_status_t st = tl_macho_segment_at(img, i, &v);
        const tl_segment_command_64_t *seg;
        if (st != TL_MACHO_OK)
            return st;
        seg = v.cmd;
        if (seg->filesize == 0)
            continue; /* __PAGEZERO and pure-BSS segments own no file bytes */
        if (fileoff >= seg->fileoff && fileoff - seg->fileoff < seg->filesize) {
            *out_vmaddr = seg->vmaddr + (fileoff - seg->fileoff);
            return TL_MACHO_OK;
        }
    }
    return TL_MACHO_E_NOTFOUND;
}

/* Returns TL_MACHO_E_ZEROFILL (not an error in the file) when vmaddr lands
 * in [vmaddr+filesize, vmaddr+vmsize): mapped zero pages with no file byte
 * behind them.  Loaders must not read those from the file. */
TL_MACHO_API tl_macho_status_t tl_macho_vmaddr_to_fileoff(const tl_macho_image_t *img,
                                                           uint64_t vmaddr,
                                                           uint64_t *out_fileoff)
{
    uint32_t i;
    int saw_zerofill = 0;
    if (img == NULL || out_fileoff == NULL)
        return TL_MACHO_E_INVAL;
    for (i = 0; i < img->segment_count; i++) {
        tl_segment_view_t v;
        tl_macho_status_t st = tl_macho_segment_at(img, i, &v);
        const tl_segment_command_64_t *seg;
        if (st != TL_MACHO_OK)
            return st;
        seg = v.cmd;
        if (vmaddr >= seg->vmaddr && vmaddr - seg->vmaddr < seg->vmsize) {
            uint64_t delta = vmaddr - seg->vmaddr;
            if (delta >= seg->filesize) {
                /* Keep looking: a later segment may back this address
                 * (segments should be disjoint, but preferring a real
                 * file byte over a zero-fill tail is always safer). */
                saw_zerofill = 1;
                continue;
            }
            *out_fileoff = seg->fileoff + delta;
            return TL_MACHO_OK;
        }
    }
    return saw_zerofill ? TL_MACHO_E_ZEROFILL : TL_MACHO_E_NOTFOUND;
}

/* --- dylib references ------------------------------------------------- */

/* Decode one LC_*_DYLIB command (either encoding).  Bytes are within a
 * validated command, so only the embedded string needs checking. */
TL_MACHO_API tl_macho_status_t tl_macho_dylib_view_from_cmd(const uint8_t *bytes,
                                                             uint32_t cmdsize,
                                                             uint32_t cmd,
                                                             tl_dylib_view_t *out)
{
    uint32_t nameoff, i;
    int is_use;
    if (bytes == NULL || out == NULL)
        return TL_MACHO_E_INVAL;
    memset(out, 0, sizeof(*out));
    is_use = cmdsize >= 28 &&
             tl_macho_rd_le32(bytes + 12) == TL_DYLIB_USE_MARKER;
    if (cmdsize < (is_use ? 28u : 24u))
        return TL_MACHO_E_CMDS;
    nameoff = tl_macho_rd_le32(bytes + 8);
    if (nameoff < (is_use ? 28u : 24u) || nameoff >= cmdsize)
        return TL_MACHO_E_CMDS;
    for (i = nameoff; i < cmdsize; i++)
        if (bytes[i] == '\0')
            break;
    if (i >= cmdsize)
        return TL_MACHO_E_CMDS; /* install name not NUL-terminated in cmd */
    out->name = (const char *)(const void *)(bytes + nameoff);
    out->name_len = i - nameoff;
    out->cmd = cmd;
    out->is_use_encoding = is_use;
    if (is_use) {
        out->current_version = tl_macho_rd_le32(bytes + 16);
        out->compatibility_version = tl_macho_rd_le32(bytes + 20);
        out->use_flags = tl_macho_rd_le32(bytes + 24);
    } else {
        out->timestamp = tl_macho_rd_le32(bytes + 12);
        out->current_version = tl_macho_rd_le32(bytes + 16);
        out->compatibility_version = tl_macho_rd_le32(bytes + 20);
    }
    return TL_MACHO_OK;
}

TL_MACHO_API int tl_macho_is_dylib_load_cmd(uint32_t cmd)
{
    return cmd == TL_LC_LOAD_DYLIB || cmd == TL_LC_LOAD_WEAK_DYLIB ||
           cmd == TL_LC_REEXPORT_DYLIB || cmd == TL_LC_LAZY_LOAD_DYLIB ||
           cmd == TL_LC_LOAD_UPWARD_DYLIB;
}

/* Dependencies in load-command order, LC_ID_DYLIB excluded.  Callers that
 * need the identity of a dylib image use tl_macho_dylib_id() instead. */
TL_MACHO_API tl_macho_status_t tl_macho_dylib_at(const tl_macho_image_t *img,
                                                  uint32_t index,
                                                  tl_dylib_view_t *out)
{
    uint32_t off, remaining, i, seen = 0;
    if (img == NULL || img->file == NULL || out == NULL)
        return TL_MACHO_E_INVAL;
    off = (uint32_t)sizeof(tl_mach_header_64_t);
    remaining = img->sizeofcmds;
    for (i = 0; i < img->ncmds; i++) {
        uint32_t cmd, cmdsize;
        if (remaining < 8)
            return TL_MACHO_E_CMDS;
        cmd = tl_macho_rd_le32(img->file + off);
        cmdsize = tl_macho_rd_le32(img->file + off + 4);
        if (cmdsize < 8 || cmdsize > remaining)
            return TL_MACHO_E_CMDS;
        if (tl_macho_is_dylib_load_cmd(cmd)) {
            if (seen == index)
                return tl_macho_dylib_view_from_cmd(img->file + off, cmdsize,
                                                    cmd, out);
            seen++;
        }
        off += cmdsize;
        remaining -= cmdsize;
    }
    return TL_MACHO_E_NOTFOUND;
}

TL_MACHO_API tl_macho_status_t tl_macho_dylib_id(const tl_macho_image_t *img,
                                                  tl_dylib_view_t *out)
{
    uint32_t off, remaining, i;
    if (img == NULL || img->file == NULL || out == NULL)
        return TL_MACHO_E_INVAL;
    off = (uint32_t)sizeof(tl_mach_header_64_t);
    remaining = img->sizeofcmds;
    for (i = 0; i < img->ncmds; i++) {
        uint32_t cmd, cmdsize;
        if (remaining < 8)
            return TL_MACHO_E_CMDS;
        cmd = tl_macho_rd_le32(img->file + off);
        cmdsize = tl_macho_rd_le32(img->file + off + 4);
        if (cmdsize < 8 || cmdsize > remaining)
            return TL_MACHO_E_CMDS;
        if (cmd == TL_LC_ID_DYLIB)
            return tl_macho_dylib_view_from_cmd(img->file + off, cmdsize,
                                                cmd, out);
        off += cmdsize;
        remaining -= cmdsize;
    }
    return TL_MACHO_E_NOTFOUND;
}

TL_MACHO_API tl_macho_status_t tl_macho_get_uuid(const tl_macho_image_t *img,
                                                  uint8_t out_uuid16[16])
{
    if (img == NULL || out_uuid16 == NULL)
        return TL_MACHO_E_INVAL;
    if (!img->has_uuid)
        return TL_MACHO_E_NOTFOUND;
    memcpy(out_uuid16, img->uuid, 16);
    return TL_MACHO_OK;
}

TL_MACHO_API int tl_macho_is_arm64e(const tl_macho_image_t *img)
{
    return img != NULL &&
           tl_macho_subtype_base(img->cpusubtype) == TL_CPU_SUBTYPE_ARM64E;
}

/* Map length for a segment on a host with page size `host_page` (power of
 * two): vmsize rounded up, so the reservation covers the zero-fill tail.
 * The loader still has to handle the file-backed tail page specially --
 * see spec section 12. */
TL_MACHO_API tl_macho_status_t tl_macho_segment_map_length(const tl_macho_image_t *img,
                                                            const tl_segment_view_t *seg,
                                                            uint64_t host_page,
                                                            uint64_t *out_len)
{
    (void)img;
    if (seg == NULL || seg->cmd == NULL || out_len == NULL)
        return TL_MACHO_E_INVAL;
    return tl_macho_align_up_u64(seg->cmd->vmsize, host_page, out_len);
}

/* ------------------------------------------------------------------ */
/* Validation helpers used by the parser                               */
/* ------------------------------------------------------------------ */

TL_MACHO_API tl_macho_status_t tl_macho_check_linkedit_range(uint32_t off,
                                                              uint32_t size,
                                                              uint64_t file_size)
{
    if (size == 0)
        return TL_MACHO_OK;
    if (!tl_macho_range_ok(off, size, file_size))
        return TL_MACHO_E_RANGE;
    return TL_MACHO_OK;
}

TL_MACHO_API int tl_macho_section_is_zerofill(const tl_section_64_t *sec)
{
    uint32_t type;
    if (sec == NULL)
        return 0;
    type = sec->flags & TL_SECTION_TYPE_MASK;
    return type == TL_S_ZEROFILL || type == TL_S_GB_ZEROFILL ||
           type == TL_S_THREAD_LOCAL_ZEROFILL;
}

/* ------------------------------------------------------------------ */
/* The parser                                                          */
/* ------------------------------------------------------------------ */

/*
 * Parse and fully validate one thin arm64 Mach-O 64 slice.
 *
 * On TL_MACHO_OK, `img` borrows `data` (which must stay alive) and every
 * segment, section, dyld-info range, dylib string and blob range in it has
 * been checked against the buffer.  On error `img` is zeroed except for
 * fields set before the failure point; callers must not use it.
 *
 * Rejects (by design, for the translation loader): fat files (use
 * tl_macho_parse_auto), 32-bit and byte-swapped images, non-arm64 cputypes,
 * commands that overrun sizeofcmds, duplicate LC_MAIN / dyld-info /
 * chained-fixups / exports-trie commands, and any claimed file range
 * outside the slice.  Unknown non-required commands are skipped; an
 * unknown command carrying LC_REQ_DYLD is *the loader's* policy decision
 * (the parser records nothing about it) -- see spec section 4.
 */
TL_MACHO_API tl_macho_status_t tl_macho_parse(const uint8_t *data, size_t size,
                                               tl_macho_image_t *img)
{
    tl_macho_status_t st;
    uint32_t off, remaining, i;

    if (data == NULL || img == NULL)
        return TL_MACHO_E_INVAL;
    memset(img, 0, sizeof(*img));
    if (size < 4)
        return TL_MACHO_E_TRUNCATED;

    /* Magic first, by bytes, so fat/32-bit/BE inputs get precise errors. */
    {
        uint32_t magic = tl_macho_rd_le32(data);
        if (magic == TL_FAT_CIGAM || magic == TL_FAT_CIGAM_64)
            return TL_MACHO_E_FAT;
        if (magic == TL_MH_MAGIC || magic == TL_MH_CIGAM)
            return TL_MACHO_E_UNSUPPORTED32;
        if (magic == TL_MH_CIGAM_64)
            return TL_MACHO_E_BYTESWAP;
        if (magic != TL_MH_MAGIC_64)
            return TL_MACHO_E_MAGIC;
    }
    if (size < sizeof(tl_mach_header_64_t))
        return TL_MACHO_E_TRUNCATED;

    img->file = data;
    img->file_size = size;
    img->hdr = (const tl_mach_header_64_t *)(const void *)data;
    img->cputype = img->hdr->cputype;
    img->cpusubtype = img->hdr->cpusubtype;
    img->filetype = img->hdr->filetype;
    img->flags = img->hdr->flags;
    img->ncmds = img->hdr->ncmds;
    img->sizeofcmds = img->hdr->sizeofcmds;

    if (img->cputype != TL_CPU_TYPE_ARM64)
        return TL_MACHO_E_CPU;
    if (!tl_macho_range_ok(sizeof(tl_mach_header_64_t), img->sizeofcmds,
                           size))
        return TL_MACHO_E_TRUNCATED;

    off = (uint32_t)sizeof(tl_mach_header_64_t);
    remaining = img->sizeofcmds;
    for (i = 0; i < img->ncmds; i++) {
        uint32_t cmd, cmdsize;
        const uint8_t *bytes;

        if (remaining < 8)
            return TL_MACHO_E_CMDS; /* check before reading cmd/cmdsize */
        cmd = tl_macho_rd_le32(img->file + off);
        cmdsize = tl_macho_rd_le32(img->file + off + 4);
        if (cmdsize < 8 || (cmdsize % 8u) != 0 || cmdsize > remaining)
            return TL_MACHO_E_CMDS;
        bytes = img->file + off;

        switch (cmd) {
        case TL_LC_SEGMENT_64: {
            const tl_segment_command_64_t *seg =
                (const tl_segment_command_64_t *)(const void *)bytes;
            const tl_section_64_t *secs;
            uint32_t j;
            if (cmdsize < sizeof(tl_segment_command_64_t))
                return TL_MACHO_E_CMDS;
            if ((uint64_t)seg->nsects >
                (cmdsize - sizeof(tl_segment_command_64_t)) /
                    sizeof(tl_section_64_t))
                return TL_MACHO_E_CMDS;
            if (seg->vmsize > 0 &&
                tl_macho_add_overflows(seg->vmaddr, seg->vmsize))
                return TL_MACHO_E_OVERFLOW;
            if (seg->filesize > 0) {
                if (!tl_macho_range_ok(seg->fileoff, seg->filesize, size))
                    return TL_MACHO_E_RANGE;
                /* vmaddr and fileoff must agree modulo the page size or
                 * no single mapping offset can honour both. */
                if ((seg->vmaddr & (TL_MACHO_MIN_PAGE_SIZE - 1)) !=
                    (seg->fileoff & (TL_MACHO_MIN_PAGE_SIZE - 1)))
                    return TL_MACHO_E_RANGE;
            }
            secs = (const tl_section_64_t *)(const void *)(seg + 1);
            for (j = 0; j < seg->nsects; j++) {
                const tl_section_64_t *sec = &secs[j];
                if (sec->align >= 64)
                    return TL_MACHO_E_RANGE;
                if (sec->size == 0)
                    continue;
                if (tl_macho_add_overflows(sec->addr, sec->size))
                    return TL_MACHO_E_OVERFLOW;
                if (!tl_macho_section_is_zerofill(sec) &&
                    !tl_macho_range_ok(sec->offset, sec->size, size))
                    return TL_MACHO_E_RANGE;
            }
            img->segment_count++;
            img->section_count += seg->nsects;
            break;
        }
        case TL_LC_MAIN: {
            const tl_entry_point_command_t *ep =
                (const tl_entry_point_command_t *)(const void *)bytes;
            if (img->has_entry)
                return TL_MACHO_E_DUP;
            if (cmdsize < sizeof(tl_entry_point_command_t))
                return TL_MACHO_E_CMDS;
            img->has_entry = 1;
            img->entry_fileoff = ep->entryoff;
            img->stacksize = ep->stacksize;
            break;
        }
        case TL_LC_DYLD_INFO:
        case TL_LC_DYLD_INFO_ONLY: {
            const tl_dyld_info_command_t *di =
                (const tl_dyld_info_command_t *)(const void *)bytes;
            if (img->has_dyld_info)
                return TL_MACHO_E_DUP;
            if (cmdsize < sizeof(tl_dyld_info_command_t))
                return TL_MACHO_E_CMDS;
            memcpy(&img->dyld_info, di, sizeof(img->dyld_info));
            img->has_dyld_info = 1;
            st = tl_macho_check_linkedit_range(di->rebase_off, di->rebase_size, size);
            if (st != TL_MACHO_OK) return st;
            st = tl_macho_check_linkedit_range(di->bind_off, di->bind_size, size);
            if (st != TL_MACHO_OK) return st;
            st = tl_macho_check_linkedit_range(di->weak_bind_off, di->weak_bind_size, size);
            if (st != TL_MACHO_OK) return st;
            st = tl_macho_check_linkedit_range(di->lazy_bind_off, di->lazy_bind_size, size);
            if (st != TL_MACHO_OK) return st;
            st = tl_macho_check_linkedit_range(di->export_off, di->export_size, size);
            if (st != TL_MACHO_OK) return st;
            break;
        }
        case TL_LC_DYLD_CHAINED_FIXUPS: {
            const tl_linkedit_data_command_t *le =
                (const tl_linkedit_data_command_t *)(const void *)bytes;
            if (img->has_chained_fixups)
                return TL_MACHO_E_DUP;
            if (cmdsize < sizeof(tl_linkedit_data_command_t))
                return TL_MACHO_E_CMDS;
            memcpy(&img->chained_fixups, le, sizeof(img->chained_fixups));
            img->has_chained_fixups = 1;
            st = tl_macho_check_linkedit_range(le->dataoff, le->datasize, size);
            if (st != TL_MACHO_OK) return st;
            break;
        }
        case TL_LC_DYLD_EXPORTS_TRIE: {
            const tl_linkedit_data_command_t *le =
                (const tl_linkedit_data_command_t *)(const void *)bytes;
            if (img->has_exports_trie)
                return TL_MACHO_E_DUP;
            if (cmdsize < sizeof(tl_linkedit_data_command_t))
                return TL_MACHO_E_CMDS;
            memcpy(&img->exports_trie, le, sizeof(img->exports_trie));
            img->has_exports_trie = 1;
            st = tl_macho_check_linkedit_range(le->dataoff, le->datasize, size);
            if (st != TL_MACHO_OK) return st;
            break;
        }
        case TL_LC_CODE_SIGNATURE: {
            const tl_linkedit_data_command_t *le =
                (const tl_linkedit_data_command_t *)(const void *)bytes;
            if (img->has_code_signature)
                return TL_MACHO_E_DUP;
            if (cmdsize < sizeof(tl_linkedit_data_command_t))
                return TL_MACHO_E_CMDS;
            memcpy(&img->code_signature, le, sizeof(img->code_signature));
            img->has_code_signature = 1;
            st = tl_macho_check_linkedit_range(le->dataoff, le->datasize, size);
            if (st != TL_MACHO_OK) return st;
            break;
        }
        case TL_LC_UUID: {
            const tl_uuid_command_t *uc =
                (const tl_uuid_command_t *)(const void *)bytes;
            if (cmdsize < sizeof(tl_uuid_command_t))
                return TL_MACHO_E_CMDS;
            if (!img->has_uuid) { /* first wins; duplicates are harmless */
                memcpy(img->uuid, uc->uuid, 16);
                img->has_uuid = 1;
            }
            break;
        }
        case TL_LC_ENCRYPTION_INFO_64: {
            const tl_encryption_info_64_t *ei =
                (const tl_encryption_info_64_t *)(const void *)bytes;
            if (cmdsize < sizeof(tl_encryption_info_64_t))
                return TL_MACHO_E_CMDS;
            img->has_encryption = 1;
            img->cryptoff = ei->cryptoff;
            img->cryptsize = ei->cryptsize;
            img->cryptid = ei->cryptid;
            st = tl_macho_check_linkedit_range(ei->cryptoff, ei->cryptsize, size);
            if (st != TL_MACHO_OK) return st;
            break;
        }
        case TL_LC_LOAD_DYLIB:
        case TL_LC_LOAD_WEAK_DYLIB:
        case TL_LC_REEXPORT_DYLIB:
        case TL_LC_LAZY_LOAD_DYLIB:
        case TL_LC_LOAD_UPWARD_DYLIB:
        case TL_LC_ID_DYLIB: {
            tl_dylib_view_t v;
            st = tl_macho_dylib_view_from_cmd(bytes, cmdsize, cmd, &v);
            if (st != TL_MACHO_OK)
                return st;
            break;
        }
        default:
            break; /* unknown / not needed by this parser: skip by cmdsize */
        }

        off += cmdsize;
        remaining -= cmdsize;
    }
    if (remaining != 0)
        return TL_MACHO_E_CMDS; /* sizeofcmds not consumed exactly */

    /* Resolve the entry point to a preferred vmaddr.  entryoff is a file
     * offset (__TEXT-relative in practice, __TEXT.fileoff is normally 0);
     * convert through whichever segment backs that file offset. */
    if (img->has_entry) {
        tl_segment_view_t text;
        if (tl_macho_range_ok(img->entry_fileoff, 1, size) == 0)
            return TL_MACHO_E_RANGE;
        if (tl_macho_find_segment(img, TL_SEG_TEXT, &text) == TL_MACHO_OK &&
            img->entry_fileoff >= text.cmd->fileoff &&
            img->entry_fileoff - text.cmd->fileoff < text.cmd->filesize) {
            img->entry_vmaddr = text.cmd->vmaddr +
                                (img->entry_fileoff - text.cmd->fileoff);
        } else {
            st = tl_macho_fileoff_to_vmaddr(img, img->entry_fileoff,
                                            &img->entry_vmaddr);
            if (st != TL_MACHO_OK)
                return TL_MACHO_E_RANGE;
        }
    } else if (img->filetype == TL_MH_EXECUTE) {
        return TL_MACHO_E_NOENTRY;
    }
    return TL_MACHO_OK;
}

/* Parse either a thin image or a fat file (selecting the arm64 slice with
 * tl_macho_fat_select_arm64() and subtype preference ANY).  `img` borrows
 * `data`; for fat input the segments point into the chosen slice. */
TL_MACHO_API tl_macho_status_t tl_macho_parse_auto(const uint8_t *data,
                                                    size_t size,
                                                    tl_macho_image_t *img)
{
    tl_macho_kind_t kind;
    tl_macho_status_t st;
    tl_macho_slice_t slice;

    if (data == NULL || img == NULL)
        return TL_MACHO_E_INVAL;
    st = tl_macho_probe(data, size, &kind);
    if (st != TL_MACHO_OK)
        return st;
    if (kind == TL_MACHO_KIND_THIN_64)
        return tl_macho_parse(data, size, img);
    st = tl_macho_fat_select_arm64(data, size, TL_MACHO_SUBTYPE_ANY, &slice);
    if (st != TL_MACHO_OK)
        return st;
    return tl_macho_parse(slice.base, slice.size, img);
}

#endif /* TL_MACHO_H */
