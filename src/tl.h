#ifndef TL_H
#define TL_H
#define _GNU_SOURCE 1
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdint.h>
#include <stdbool.h>
#include <ctype.h>
#include <errno.h>
#include <math.h>
#include <dlfcn.h>
#include <unistd.h>
#include <signal.h>
#include <setjmp.h>
#include <pthread.h>
#include <dirent.h>
#include <mach-o/loader.h>
#include <mach-o/fat.h>
#include <mach-o/nlist.h>
#include <mach-o/fixup-chains.h>
#include <libkern/OSByteOrder.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <libgen.h>

extern char **environ;
extern long tl_host_call(void *fn, long a0,long a1,long a2,long a3,long a4,long a5,
                         uint64_t *stack_args, long n_stack);
extern long tl_host_call_fp(void *fn, long a0,long a1,long a2,long a3,long a4,long a5,
                            unsigned __int128 *fp_bits, long nfp, uint64_t *stack_args, long n_stack,
                            unsigned __int128 *fp_out);

static inline uint64_t align_up(uint64_t v,uint64_t a){ return (v+a-1)&~(a-1); }
static inline int64_t sext(uint64_t v,int bits){ if(bits>=64) return (int64_t)v; uint64_t m=1ULL<<(bits-1); return (int64_t)((v^m)-m); }

/* globals owned by memory.c */
extern bool g_trace, g_trace_imports;
extern uint64_t g_max_steps;
extern _Thread_local sigjmp_buf g_fault_jb;
extern _Thread_local volatile sig_atomic_t g_fault_armed;
extern _Thread_local uint64_t g_fault_addr;
extern _Thread_local uint64_t g_cur_pc;
extern uint64_t g_store_gen;
#define MAX_REGIONS 65536
typedef struct{ uint64_t lo,hi; } Region;
extern Region g_regions[MAX_REGIONS];
extern int g_nregions;
extern pthread_mutex_t g_regions_lock;
void fault_handler(int sig,siginfo_t*info,void*ctx);
void add_region(uint64_t lo,uint64_t hi);
void remove_region_range(uint64_t lo,uint64_t hi);
bool in_regions(uint64_t a,uint64_t sz);
uint64_t rd_mem(uint64_t addr,int size);
void wr_mem(uint64_t addr,uint64_t v,int size);
static inline uint64_t strip_pac(uint64_t a);
uint64_t strip_pac_impl(uint64_t a);
static inline uint64_t strip_pac(uint64_t a){ return strip_pac_impl(a); }

/* CPU state (defined in interp.c) */
typedef struct{ uint64_t x[31]; uint64_t sp,pc; bool N,Z,C,V; uint64_t v[32][2]; } Cpu;
extern _Thread_local Cpu cpu;
extern _Thread_local unsigned char *tl_tcb_ptr;
int run_interp(void);

/* imports / host calls (hostcall.c) */
#define MAX_IMPORTS 200000
#define MAX_GUEST_SYMS 200000
typedef struct{ char *name; void *fn; int warned; } Import;
extern Import g_imports[MAX_IMPORTS];
extern int g_nimports;
extern pthread_mutex_t g_imports_lock;
typedef struct{ char *name; uint64_t addr; } GuestSym;
extern GuestSym g_guest_syms[];
extern int32_t g_guest_hash[];
extern int g_guest_hash_init;
extern int g_nguest_syms;
uint64_t guest_sym_lookup(const char *name);
void guest_sym_add(const char *name,uint64_t addr);
void* resolve_symbol(const char *sym);
void guest_class_register(uint64_t klass);
void guest_category_register(uint64_t cat);
uint64_t guest_class_lookup(const char *name);
uint64_t tl_mirror_guest_super(uint64_t gklass);
uint32_t tl_host_instance_size(uint64_t hostcls);
void guest_patch_image_ivars(void);
const char* import_name_for_pc(uint64_t pc);
void host_call_dispatch(const char*name,void*fn);
int64_t run_guest_fn2(uint64_t fn,uint64_t a0,uint64_t a1);
void* guest_thread_entry(void*arg);
void drain_atexit_filtered(uint64_t dso_filter);
void drain_tlv_dtors(void);
extern char *g_libs[32]; extern int g_nlibs;
extern void *g_libhandles[32];

extern uint64_t g_guest_image_actual;
extern int g_dep_images_count;

/* TLS descriptors (types here, storage in hostcall.c) */
typedef struct { uint64_t desc_addr; int image_id; uint64_t template_addr,template_size; uint64_t *init_funcs; int n_init_funcs; int key; } TlvDesc;
extern TlvDesc g_tlv[];
extern int g_ntlv, g_tlv_key_counter, g_tlv_image_counter;

/* loader state (loader.c) */
extern unsigned char *g_file; extern size_t g_filesize;
extern uint64_t g_slice_off;
extern const struct mach_header_64 *g_hdr;
extern struct segment_command_64 *g_segs[64]; extern int g_nsegs;
extern uint64_t g_entry_pref, g_image_pref_base, g_slide, g_image_actual, g_routines_init_pref;
extern uint32_t g_chained_off,g_chained_size;
extern uint32_t g_bind_off,g_bind_size,g_weak_off,g_weak_size,g_lazy_off,g_lazy_size,g_rebase_off,g_rebase_size;
extern uint32_t g_symoff,g_nsyms,g_stroff,g_strsize;
extern uint32_t g_indirect_off,g_nindirect;
extern struct section_64 *g_sections[1024]; extern int g_nsections;
extern uint32_t g_exports_off,g_exports_size;
extern char *g_rpaths[16]; extern int g_nrpaths;
extern uint64_t g_dep_inits[512]; extern int g_ndep_inits;
bool load_file(const char*path);
bool map_guest(void);
int apply_image_binds(void);
void register_exports_current(void);
uint64_t guest_load_image_at_runtime(const char *path);
/* per-image dlsym capture, armed by loader.c around dep_phase1 (storage: hostcall.c) */
extern GuestSym *g_dl_capture;
extern int g_dl_capture_n, g_dl_capture_cap, g_dl_capture_on;
extern char *g_guest_exec_path;
void scan_tlv_image(void);
void load_guest_deps(const char*exec_path);
int prot_of(uint32_t p);
const char* sym_name(uint32_t idx);
#endif
