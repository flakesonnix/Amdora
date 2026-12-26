/*
 * tl - Translation Layer: run Apple Silicon (arm64) Mach-O CLI binaries on Intel x86_64 macOS.
 *
 * Inverse Rosetta: a user-mode Mach-O loader + AArch64 interpreter.
 *  - loads thin/fat arm64 Mach-O at a slid virtual address (host process keeps its own image)
 *  - applies chained fixups / classic dyld binds, resolving imports against the HOST
 *    (x86_64 slice of) libSystem via dlopen/dlsym
 *  - interprets a practical subset of AArch64 (int + branches + load/store)
 *  - when guest PC reaches a host function pointer, marshals AAPCS64/Darwin args to SysV x86_64
 *    and calls it natively, resumes at LR
 *
 * Honest v1 scope: CLI/console binaries using libc/POSIX. No GUI .app, no ObjC/Swift runtime,
 * no FP/NEON guest code yet (traps loudly), no guest threads. See README.md / agents/.
 */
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
#include <mach-o/loader.h>
#include <mach-o/fat.h>
#include <mach-o/nlist.h>
#include <mach-o/fixup-chains.h>
#include <libkern/OSByteOrder.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <libgen.h>
#include <pthread.h>
#include <dirent.h>

extern long tl_host_call(void *fn, long a0,long a1,long a2,long a3,long a4,long a5,
                         uint64_t *stack_args, long n_stack);
extern long tl_host_call_fp(void *fn, long a0,long a1,long a2,long a3,long a4,long a5,
                            unsigned __int128 *fp_bits, long nfp, uint64_t *stack_args, long n_stack,
                            unsigned __int128 *fp_out);
extern char **environ;

/* ---------------- utilities ---------------- */
static bool g_trace=false, g_trace_imports=false;
static uint64_t g_max_steps=0;
static uint64_t align_up(uint64_t v,uint64_t a){ return (v+a-1)&~(a-1); }
static int64_t sext(uint64_t v,int bits){ if(bits>=64) return (int64_t)v; uint64_t m=1ULL<<(bits-1); return (int64_t)((v^m)-m); }

static _Thread_local sigjmp_buf g_fault_jb; static _Thread_local volatile sig_atomic_t g_fault_armed=0;
static _Thread_local uint64_t g_fault_addr=0;
static void fault_handler(int sig,siginfo_t*info,void*ctx){
    (void)ctx; if(g_fault_armed){ g_fault_addr=(uint64_t)info->si_addr; siglongjmp(g_fault_jb, sig); }
    _exit(128+sig);
}

/* ---------------- guest memory regions ---------------- */
#define MAX_REGIONS 256
typedef struct{ uint64_t lo,hi; } Region;
static Region g_regions[MAX_REGIONS]; static int g_nregions=0;
static pthread_mutex_t g_regions_lock = PTHREAD_MUTEX_INITIALIZER;
static void add_region(uint64_t lo,uint64_t hi){
    pthread_mutex_lock(&g_regions_lock);
    if(g_nregions<MAX_REGIONS){ g_regions[g_nregions].lo=lo; g_regions[g_nregions].hi=hi; g_nregions++; }
    pthread_mutex_unlock(&g_regions_lock);
}
static bool in_regions(uint64_t a,uint64_t sz){
    for(int i=0;i<g_nregions;i++) if(a>=g_regions[i].lo && a+sz<=g_regions[i].hi && a+sz>=a) return true;
    return false;
}
/* guest memory access. Validated fast-path for our mappings; other pointers (e.g. host
 * malloc results handed back to the guest) are attempted and recovered via SIGSEGV jmp. */
static _Thread_local uint64_t g_cur_pc=0;
static bool mem_ok(uint64_t a,uint64_t sz){ return in_regions(a,sz); }
#define CHECK_MEM(addr,sz) do{ if(!mem_ok((addr),(sz))){ /* still try: may be host heap ptr; segv handler recovers */ } }while(0)
static uint64_t rd_mem(uint64_t addr,int size){ /* size 1,2,4,8 */
    CHECK_MEM(addr,size); uint64_t v=0;
    if(sigsetjmp(g_fault_jb,1)){ fprintf(stderr,"tl-run: guest memory fault reading %#llx at pc=%#llx\n",(unsigned long long)g_fault_addr,(unsigned long long)g_cur_pc); exit(139); }
    g_fault_armed=1; memcpy(&v,(void*)(uintptr_t)addr,size); g_fault_armed=0; return v;
}
static uint64_t g_store_gen=0;
static void wr_mem(uint64_t addr,uint64_t v,int size){
    __atomic_fetch_add(&g_store_gen,1,__ATOMIC_RELAXED);
    CHECK_MEM(addr,size);
    if(sigsetjmp(g_fault_jb,1)){ fprintf(stderr,"tl-run: guest memory fault writing %#llx at pc=%#llx\n",(unsigned long long)g_fault_addr,(unsigned long long)g_cur_pc); exit(139); }
    g_fault_armed=1; memcpy((void*)(uintptr_t)addr,&v,size); g_fault_armed=0;
}

/* ---------------- imports ---------------- */
typedef struct{ char *name; void *fn; int warned; } Import;
#define MAX_IMPORTS 200000
static Import g_imports[MAX_IMPORTS]; static int g_nimports=0;
static void *g_libsystem=NULL;
static long host_stub(void){ return 0; }
static const char *variadic_fixed(const char*n,int*fixed){
    static const struct{ const char *n; int f; } T[]={
        {"printf",1},{"fprintf",2},{"sprintf",2},{"snprintf",3},{"dprintf",2},
        {"scanf",1},{"fscanf",2},{"sscanf",2},{"syslog",2},{"open",2},{"openat",3},
        {"execl",1},{"execle",1},{"execlp",1},{"fcntl",2},{"ioctl",3},
        {"err",2},{"warn",1},{"errx",2},{"warnx",1},{"printf_chk",5},{"__printf_chk",5},
        {"wprintf",1},{"fwprintf",2},{"swprintf",3},
    };
    for(unsigned i=0;i<sizeof(T)/sizeof(T[0]);i++) if(!strcmp(n,T[i].n)){ *fixed=T[i].f; return T[i].n; }
    return NULL;
}
static pthread_mutex_t g_imports_lock = PTHREAD_MUTEX_INITIALIZER;
static char *g_libs[32]; static int g_nlibs=0;
#define MAX_GUEST_SYMS 200000
typedef struct { char *name; uint64_t addr; } GuestSym;
static GuestSym g_guest_syms[MAX_GUEST_SYMS]; static int g_nguest_syms=0;
static uint64_t guest_sym_lookup(const char *name){
    for(int i=0;i<g_nguest_syms;i++) if(!strcmp(g_guest_syms[i].name,name)) return g_guest_syms[i].addr;
    return 0;
}
static void guest_sym_add(const char *name,uint64_t addr){
    if(!addr||g_nguest_syms>=MAX_GUEST_SYMS) return;
    /* no dedup scan (O(n^2) at load); lookup is first-match, dyld load order */
    g_guest_syms[g_nguest_syms].name=strdup(name);
    g_guest_syms[g_nguest_syms].addr=addr;
    g_nguest_syms++;
}
static void* g_libhandles[32];
static char *g_guest_exec_path=NULL;
static uint64_t g_guest_image_actual=0;
static int g_dep_images_count=0;
static void* resolve_symbol(const char *sym){
    pthread_mutex_lock(&g_imports_lock);
    const char *name=sym; if(name[0]=='_') name++; /* Mach-O leading underscore */
    for(int i=0;i<g_nimports;i++) if(!strcmp(g_imports[i].name,name)){ void *f=g_imports[i].fn; pthread_mutex_unlock(&g_imports_lock); return f; }
    { uint64_t ga=guest_sym_lookup(name);
      if(!ga){ char tmp[1024]; snprintf(tmp,sizeof(tmp),"_%s",name); ga=guest_sym_lookup(tmp); }
      if(ga){
        if(g_trace_imports) fprintf(stderr,"tl-run: import %s -> guest %#llx\n",sym,(unsigned long long)ga);
        if(g_nimports<MAX_IMPORTS){ g_imports[g_nimports].name=strdup(name); g_imports[g_nimports].fn=(void*)(uintptr_t)ga; g_imports[g_nimports].warned=0; g_nimports++; }
        void *gf=(void*)(uintptr_t)ga; pthread_mutex_unlock(&g_imports_lock); return gf;
      } }
    void *fn=NULL;
    if(!g_libsystem) g_libsystem=dlopen("/usr/lib/libSystem.B.dylib",RTLD_NOW|RTLD_GLOBAL);
    {
        static const struct { const char *from,*to; } remap[]={
            {"stat","stat$INODE64"},{"fstat","fstat$INODE64"},{"lstat","lstat$INODE64"},
            {"fstatat","fstatat$INODE64"},{"stat64","stat$INODE64"},{"fstat64","fstat$INODE64"},
            {"lstat64","lstat$INODE64"},{"fstatat64","fstatat$INODE64"},
            {"statfs","statfs$INODE64"},{"fstatfs","fstatfs$INODE64"},{"getfsstat","getfsstat$INODE64"},
        };
        const char *mapped=NULL;
        for(unsigned i=0;i<sizeof(remap)/sizeof(remap[0]);i++) if(!strcmp(name,remap[i].from)){ mapped=remap[i].to; break; }
        const char *cands[2]; int ncand=0;
        if(mapped) cands[ncand++]=mapped;
        cands[ncand++]=name;
        for(int ci=0;ci<ncand&&!fn;ci++){
            if(g_libsystem) fn=dlsym(g_libsystem,cands[ci]);
            if(!fn) fn=dlsym(RTLD_DEFAULT,cands[ci]);
        }
        if(!fn){
            for(int i=0;i<g_nlibs;i++){
                if(!g_libhandles[i]) g_libhandles[i]=dlopen(g_libs[i],RTLD_NOW|RTLD_GLOBAL);
                if(g_libhandles[i]){ for(int ci=0;ci<ncand&&!fn;ci++) fn=dlsym(g_libhandles[i],cands[ci]); if(fn) break; }
            }
        }
        if(!fn) for(int ci=0;ci<ncand&&!fn;ci++) fn=dlsym(RTLD_DEFAULT,cands[ci]);
    }
    if(!fn && !strcmp(name,"dyld_stub_binder")) fn=(void*)host_stub;
    if(!fn){
        if(g_trace_imports) fprintf(stderr,"tl-run: unresolved import %s -> stub returning 0\n",sym);
        fn=(void*)host_stub;
    } else if(g_trace_imports) fprintf(stderr,"tl-run: import %s -> host %p\n",sym,fn);
    if(g_nimports<MAX_IMPORTS){ g_imports[g_nimports].name=strdup(name); g_imports[g_nimports].fn=fn; g_imports[g_nimports].warned=0; g_nimports++; }
    pthread_mutex_unlock(&g_imports_lock);
    return fn;
}
static const char* import_name_for_pc(uint64_t pc){
    if(in_regions(pc,1)) return NULL; /* guest code address, not a host import */
    pthread_mutex_lock(&g_imports_lock);
    const char *res=NULL;
    for(int i=0;i<g_nimports;i++) if((uint64_t)(uintptr_t)g_imports[i].fn==pc){ res=g_imports[i].name; break; }
    pthread_mutex_unlock(&g_imports_lock);
    return res;
}

/* ---------------- CPU ---------------- */
typedef struct{ uint64_t x[31]; uint64_t sp,pc; bool N,Z,C,V; uint64_t v[32][2]; } Cpu;
static _Thread_local Cpu cpu;
static uint64_t get_reg(int r,int sf,int use_sp){ if(r==31) return use_sp?cpu.sp:0; uint64_t v=cpu.x[r]; return sf?v:(uint32_t)v; }
static void set_reg(int r,int sf,int use_sp,uint64_t v){ if(r==31){ if(use_sp) cpu.sp=v; return; } cpu.x[r]= sf?v:(uint32_t)v; }
static uint64_t mask_sz(int sf){ return sf?~0ULL:0xFFFFFFFFULL; }
static void set_nz(uint64_t r,int sf){ uint64_t m=mask_sz(sf); r&=m; cpu.Z=(r==0); cpu.N= sf?(r>>63):(r>>31)&1; }
static uint64_t do_add(uint64_t a,uint64_t b,int sf,int setf,int issub){
    uint64_t m=mask_sz(sf); a&=m; b&=m; uint64_t r = issub?(a-b):(a+b); r&=m;
    if(setf){
        cpu.C = issub ? (a>=b) : (r<a);
        bool sa=(a>>(sf?63:31))&1, sb=(b>>(sf?63:31))&1, sr=(r>>(sf?63:31))&1;
        cpu.V = issub ? (sa!=sb && sr!=sa) : (sa==sb && sr!=sa);
        set_nz(r,sf);
    }
    return r;
}
static bool cond_true(int c){
    switch(c&0xF){
        case 0: return cpu.Z; case 1: return !cpu.Z; case 2: return cpu.C; case 3: return !cpu.C;
        case 4: return cpu.N; case 5: return !cpu.N; case 6: return cpu.V; case 7: return !cpu.V;
        case 8: return cpu.C&&!cpu.Z; case 9: return !cpu.C||cpu.Z;
        case 10: return cpu.N==cpu.V; case 11: return cpu.N!=cpu.V;
        case 12: return !cpu.Z&&(cpu.N==cpu.V); case 13: return cpu.Z||(cpu.N!=cpu.V);
        default: return true;
    }
}
static uint64_t strip_pac(uint64_t a){ uint64_t b=a&0x0000FFFFFFFFFFFFULL; return in_regions(b,1)?b:a; }
/* NEON register helpers: lane 0 is low bits */
static unsigned __int128 get_v128(int r){ unsigned __int128 v=0; memcpy(&v,cpu.v[r],16); return v; }
static void set_v128(int r,unsigned __int128 v){ unsigned __int128 t=v; memcpy(cpu.v[r],&t,16); }
static uint64_t get_elem(unsigned __int128 v,int idx,int esz){
    int sh=idx*esz*8; if(sh>=128) return 0; uint64_t m = esz>=8?~0ULL:((1ULL<<(esz*8))-1);
    return (uint64_t)(v>>sh)&m;
}
static unsigned __int128 set_elem(unsigned __int128 v,int idx,int esz,uint64_t val){
    int sh=idx*esz*8; uint64_t m = esz>=8?~0ULL:((1ULL<<(esz*8))-1);
    unsigned __int128 mask=(unsigned __int128)m<<sh;
    return (v&~mask)|(((unsigned __int128)(val&m))<<sh);
}

/* forward */
static int run_interp(void);
static void* guest_thread_entry(void*arg);

/* ---------------- Mach-O loading ---------------- */
typedef struct{ const struct segment_command_64 *cmd; uint64_t fileoff_adjust; } SegInfo;
static unsigned char *g_file=NULL; static size_t g_filesize=0;
static uint64_t g_slice_off=0; /* offset of mach header in file */
static const struct mach_header_64 *g_hdr=NULL;
static struct segment_command_64 *g_segs[64]; static int g_nsegs=0;
static uint64_t g_entry_pref=0, g_image_pref_base=0, g_slide=0, g_image_actual=0;
static uint64_t g_routines_init_pref=0;
static uint32_t g_chained_off=0,g_chained_size=0;
static uint32_t g_bind_off=0,g_bind_size=0,g_weak_off=0,g_weak_size=0,g_lazy_off=0,g_lazy_size=0,g_rebase_off=0,g_rebase_size=0;
static uint32_t g_symoff=0,g_nsyms=0,g_stroff=0,g_strsize=0;
static uint32_t g_indirect_off=0,g_nindirect=0;
static struct section_64 *g_sections[1024]; static int g_nsections=0;
static uint32_t g_exports_off=0,g_exports_size=0;
static char *g_rpaths[16]; static int g_nrpaths=0;
static uint64_t g_dep_inits[512]; static int g_ndep_inits=0;
static const char* sym_name(uint32_t idx){
    if(idx>=g_nsyms) return "";
    uint32_t strx=*(uint32_t*)(g_file+g_slice_off+g_symoff+ (uint64_t)idx*16);
    if(strx<g_strsize) return (const char*)(g_file+g_slice_off+g_stroff+strx);
    return "";
}
static int prot_of(uint32_t p){ int r=0; if(p&VM_PROT_READ)r|=PROT_READ; if(p&VM_PROT_WRITE)r|=PROT_WRITE; if(p&VM_PROT_EXECUTE)r|=PROT_EXEC; return r; }

static bool load_file(const char*path){
    FILE*f=fopen(path,"rb"); if(!f){ fprintf(stderr,"tl-run: cannot open %s: %s\n",path,strerror(errno)); return false; }
    fseek(f,0,SEEK_END); long sz=ftell(f); fseek(f,0,SEEK_SET);
    g_file=malloc(sz); if(fread(g_file,1,sz,f)!=(size_t)sz){fclose(f);return false;} fclose(f); g_filesize=sz;
    uint32_t magic=*(uint32_t*)g_file;
    if(magic==FAT_MAGIC||magic==FAT_CIGAM){
        /* fat header is big-endian */
        uint32_t nfat=OSSwapInt32(((struct fat_header*)g_file)->nfat_arch);
        int found=0;
        for(uint32_t i=0;i<nfat;i++){
            struct fat_arch *a=(void*)(g_file+sizeof(struct fat_header)+i*sizeof(struct fat_arch));
            uint32_t ct=OSSwapInt32(a->cputype);
            if(ct==(uint32_t)CPU_TYPE_ARM64){ g_slice_off=OSSwapInt32(a->offset); found=1; break; }
        }
        if(!found){ fprintf(stderr,"tl-run: fat binary has no arm64 slice\n"); return false; }
    } else if(magic==MH_MAGIC_64){
        g_slice_off=0;
    } else { fprintf(stderr,"tl-run: not a Mach-O binary (magic %#x)\n",magic); return false; }
    g_hdr=(void*)(g_file+g_slice_off);
    if(g_hdr->magic!=MH_MAGIC_64){ fprintf(stderr,"tl-run: slice is not Mach-O 64\n"); return false; }
    if((g_hdr->cputype&0xFFFFFFu)!=12u){ fprintf(stderr,"tl-run: cpu type %#x is not arm64 - nothing to translate\n",g_hdr->cputype); return false; } /* CPU_TYPE_ARM=12, ABI64 bit stripped */
    g_exports_off=0; g_exports_size=0; g_nrpaths=0;
    g_chained_off=0; g_chained_size=0;
    g_rebase_off=0; g_rebase_size=0; g_bind_off=0; g_bind_size=0;
    g_weak_off=0; g_weak_size=0; g_lazy_off=0; g_lazy_size=0;
    g_symoff=0; g_nsyms=0; g_stroff=0; g_strsize=0;
    g_indirect_off=0; g_nindirect=0; g_nsections=0;
    g_routines_init_pref=0; g_image_pref_base=0;
    /* collect load commands */
    unsigned char *p=(unsigned char*)g_hdr+sizeof(*g_hdr);
    g_nsegs=0; g_entry_pref=0;
    for(uint32_t i=0;i<g_hdr->ncmds;i++){
        struct load_command *lc=(void*)p;
        switch(lc->cmd){
            case LC_SEGMENT_64: {
                struct segment_command_64 *sg=(void*)lc;
                if(g_nsegs<64) g_segs[g_nsegs++]=sg;
                if(g_nsections+sg->nsects<=1024) for(uint32_t s=0;s<sg->nsects;s++) g_sections[g_nsections++]=(void*)(p+sizeof(*sg)+s*sizeof(struct section_64));
                if(!g_image_pref_base && sg->vmsize && strcmp(sg->segname,"__PAGEZERO")) g_image_pref_base=sg->vmaddr;
                break; }
            case LC_MAIN: g_entry_pref=g_segs[0]?0:0; { struct entry_point_command *e=(void*)lc; /* resolved after mapping using __TEXT */ (void)e; } break;
            case LC_DYLD_CHAINED_FIXUPS: { struct linkedit_data_command *d=(void*)lc; g_chained_off=d->dataoff; g_chained_size=d->datasize; break; }
            case LC_DYLD_INFO: case LC_DYLD_INFO_ONLY: {
                struct dyld_info_command *d=(void*)lc;
                g_rebase_off=d->rebase_off; g_rebase_size=d->rebase_size;
                g_bind_off=d->bind_off; g_bind_size=d->bind_size;
                g_weak_off=d->weak_bind_off; g_weak_size=d->weak_bind_size;
                g_lazy_off=d->lazy_bind_off; g_lazy_size=d->lazy_bind_size;
                g_exports_off=d->export_off; g_exports_size=d->export_size; break; }
            case LC_SYMTAB: { struct symtab_command *s=(void*)lc; g_symoff=s->symoff; g_nsyms=s->nsyms; g_stroff=s->stroff; g_strsize=s->strsize; break; }
            case LC_DYSYMTAB: { struct dysymtab_command *d=(void*)lc; g_indirect_off=d->indirectsymoff; g_nindirect=d->nindirectsyms; break; }
            case LC_DYLD_EXPORTS_TRIE: { struct linkedit_data_command *d=(void*)lc; g_exports_off=d->dataoff; g_exports_size=d->datasize; break; }
            case LC_RPATH: { struct rpath_command *r=(void*)lc; if(g_nrpaths<16) g_rpaths[g_nrpaths++]=strdup((char*)lc+r->path.offset); break; }
            case LC_LOAD_DYLIB: case LC_LOAD_WEAK_DYLIB: case LC_REEXPORT_DYLIB: case LC_LOAD_UPWARD_DYLIB: {
                struct dylib_command *d=(void*)lc;
                if(g_nlibs<32) g_libs[g_nlibs++]=strdup((char*)lc+d->dylib.name.offset);
                break; }
            case LC_ROUTINES_64: { struct routines_command_64 *rc=(void*)lc; g_routines_init_pref=rc->init_address; break; }
            case LC_THREAD: case LC_UNIXTHREAD: {
                struct thread_command *t=(void*)lc; uint32_t *fl=(void*)((char*)lc+sizeof(*lc));
                /* flavor COUNT... pc is at offset for arm64_thread_state64: x[29],sp,pc */
                if(t->cmd==LC_THREAD||t->cmd==LC_UNIXTHREAD){
                    for(uint32_t off=16; off+8<=lc->cmdsize; off+=4){ (void)fl; (void)off; break; }
                } break; }
            default: break;
        }
        p+=lc->cmdsize;
    }
    /* entry: LC_MAIN entryoff relative to __TEXT vmaddr */
    {
        unsigned char *q=(unsigned char*)g_hdr+sizeof(*g_hdr);
        for(uint32_t i=0;i<g_hdr->ncmds;i++){ struct load_command *lc=(void*)q;
            if(lc->cmd==LC_MAIN){ struct entry_point_command *e=(void*)lc; g_entry_pref=g_image_pref_base+e->entryoff; }
            if((lc->cmd==LC_THREAD||lc->cmd==LC_UNIXTHREAD)&&!g_entry_pref){
                /* thread_command(8) + flavor,count(8) + arm64_thread_state64{x[29],fp,lr,sp,pc} */
                if(lc->cmdsize>=16+33*8){
                    uint64_t *state=(uint64_t*)((char*)lc+16);
                    g_entry_pref=state[32]; /* pc */
                }
            }
            q+=lc->cmdsize; }
    }
    if(!g_entry_pref){ /* fallback: __text section addr */
        for(int i=0;i<g_nsections;i++) if(!strcmp(g_sections[i]->sectname,"__text")){ g_entry_pref=g_sections[i]->addr; break; }
    }
    return g_entry_pref!=0;
}

/* classic dyld bind/rebase opcode streams */
static uint64_t uleb(const unsigned char**pp,const unsigned char*end){
    uint64_t r=0; int sh=0; const unsigned char*p=*pp;
    while(p<end){ unsigned char b=*p++; r|=(uint64_t)(b&0x7F)<<sh; if(!(b&0x80))break; sh+=7; }
    *pp=p; return r;
}
static int64_t sleb(const unsigned char**pp,const unsigned char*end){
    uint64_t r=0; int sh=0; const unsigned char*p=*pp; unsigned char b=0;
    while(p<end){ b=*p++; r|=(uint64_t)(b&0x7F)<<sh; sh+=7; if(!(b&0x80))break; }
    *pp=p; return (sh<64 && (b&0x40)) ? (int64_t)(r|(~0ULL<<sh)) : (int64_t)r;
}
static int apply_bind_stream(uint32_t off,uint32_t size,int is_rebase){
    const unsigned char *p=g_file+g_slice_off+off, *end=p+size;
    char sym[512]={0}; uint64_t segaddr=0; uint64_t offset=0; int64_t addend=0;
    if(!is_rebase){
        while(p<end){
            unsigned char op=*p++; int opc=op>>4, imm=op&0xF;
            switch(opc){
                case 0: break; /* DONE: end regular / record separator lazy */
                case 1: break; /* SET_DYLIB_ORDINAL_IMM */
                case 2: (void)uleb(&p,end); break; /* SET_DYLIB_ORDINAL_ULEB */
                case 3: break; /* SET_DYLIB_SPECIAL_IMM */
                case 4: { const unsigned char*s=p; while(p<end&&*p)p++; size_t l=(size_t)(p-s); if(l>=sizeof(sym))l=sizeof(sym)-1; memcpy(sym,s,l); sym[l]=0; if(p<end)p++; break; }
                case 5: break; /* SET_TYPE_IMM (pointer assumed) */
                case 6: addend=sleb(&p,end); break; /* SET_ADDEND_SLEB */
                case 7: { uint64_t offv=uleb(&p,end); segaddr=0; if(imm<g_nsegs) segaddr=g_segs[imm]->vmaddr+g_slide; offset=offv; break; }
                case 8: offset+=uleb(&p,end); break; /* ADD_ADDR_ULEB */
                case 9: { void*fn=resolve_symbol(sym); wr_mem(segaddr+offset,(uint64_t)(uintptr_t)fn+addend,8); offset+=8; break; } /* DO_BIND */
                case 10: { uint64_t adv=uleb(&p,end); void*fn=resolve_symbol(sym); wr_mem(segaddr+offset,(uint64_t)(uintptr_t)fn+addend,8); offset+=adv+8; break; }
                case 11: { void*fn=resolve_symbol(sym); wr_mem(segaddr+offset,(uint64_t)(uintptr_t)fn+addend,8); offset+=(uint64_t)imm*8+8; break; }
                case 12: { uint64_t cnt=uleb(&p,end), skip=uleb(&p,end); for(uint64_t i=0;i<cnt;i++){ void*fn=resolve_symbol(sym); wr_mem(segaddr+offset,(uint64_t)(uintptr_t)fn+addend,8); offset+=skip+8; } break; }
                default: fprintf(stderr,"tl-run: unsupported bind opcode %d (threaded binds not supported)\n",opc); return -1;
            }
        }
        return 1;
    }
    /* rebase stream (different opcode numbering) */
    while(p<end){
        unsigned char op=*p++; int opc=op>>4, imm=op&0xF;
        switch(opc){
            case 0: return 1;
            case 1: break; /* SET_TYPE_IMM */
            case 2: { uint64_t offv=uleb(&p,end); segaddr=0; if(imm<g_nsegs) segaddr=g_segs[imm]->vmaddr+g_slide; offset=offv; break; }
            case 3: offset+=uleb(&p,end); break;
            case 4: offset+=(uint64_t)imm*8; break;
            case 5: for(int i=0;i<imm;i++){ uint64_t loc=segaddr+offset; wr_mem(loc,rd_mem(loc,8)+g_slide,8); offset+=8; } break;
            case 6: { uint64_t cnt=uleb(&p,end); for(uint64_t i=0;i<cnt;i++){ uint64_t loc=segaddr+offset; wr_mem(loc,rd_mem(loc,8)+g_slide,8); offset+=8; } break; }
            case 7: { uint64_t adv=uleb(&p,end); uint64_t loc=segaddr+offset; wr_mem(loc,rd_mem(loc,8)+g_slide,8); offset+=adv+8; break; }
            case 8: { uint64_t cnt=uleb(&p,end), skip=uleb(&p,end); for(uint64_t i=0;i<cnt;i++){ uint64_t loc=segaddr+offset; wr_mem(loc,rd_mem(loc,8)+g_slide,8); offset+=skip+8; } break; }
            default: fprintf(stderr,"tl-run: unsupported rebase opcode %d\n",opc); return -1;
        }
    }
    return 1;
}

static int apply_chained(void){
    if(!g_chained_off) return 0;
    const unsigned char *base=g_file+g_slice_off+g_chained_off;
    struct dyld_chained_fixups_header *h=(void*)base;
    struct dyld_chained_starts_in_image *starts=(void*)(base+h->starts_offset);
    /* imports */
    uint64_t *import_vals=NULL;
    if(h->imports_count){
        import_vals=calloc(h->imports_count,sizeof(uint64_t));
        for(uint32_t i=0;i<h->imports_count;i++){
            const char *name=NULL; int64_t iadd=0;
            if(h->imports_format==1){ struct dyld_chained_import *im=(void*)(base+h->imports_offset+i*sizeof(struct dyld_chained_import)); name=(const char*)(base+h->symbols_offset+im->name_offset); }
            else if(h->imports_format==2){ struct dyld_chained_import_addend *im=(void*)(base+h->imports_offset+i*(sizeof(struct dyld_chained_import_addend))); name=(const char*)(base+h->symbols_offset+im->name_offset); iadd=im->addend; }
            else if(h->imports_format==3){ struct dyld_chained_import_addend64 *im=(void*)(base+h->imports_offset+i*(sizeof(struct dyld_chained_import_addend64))); name=(const char*)(base+h->symbols_offset+im->name_offset); iadd=(int64_t)im->addend; }
            else { fprintf(stderr,"tl-run: unsupported chained imports_format %u\n",h->imports_format); free(import_vals); return -1; }
            import_vals[i]=(uint64_t)(uintptr_t)resolve_symbol(name)+iadd;
        }
    }
    for(uint32_t s=0;s<starts->seg_count;s++){
        uint32_t soff=starts->seg_info_offset[s]; if(!soff) continue;
        struct dyld_chained_starts_in_segment *seg=(void*)((unsigned char*)starts+soff);
        uint64_t seg_actual=g_image_actual+seg->segment_offset;
        for(int pg=0;pg<seg->page_count;pg++){
            uint16_t ps=seg->page_start[pg]; if(ps==DYLD_CHAINED_PTR_START_NONE) continue;
            uint16_t starts_list[64]; int nstarts=0;
            if(ps&DYLD_CHAINED_PTR_START_MULTI){
                uint16_t *cs=&seg->page_start[seg->page_count]; int idx=ps&0x7FFF;
                for(int k=0;k<200;k++){ uint16_t v=cs[idx+k]; starts_list[nstarts++]=v&0x7FFF; if(v&DYLD_CHAINED_PTR_START_LAST||nstarts>=64)break; }
            } else starts_list[nstarts++]=ps;
            for(int si=0;si<nstarts;si++){
                uint64_t addr=seg_actual+(uint64_t)pg*seg->page_size+starts_list[si];
                for(int guard=0;guard<100000;guard++){
                    uint64_t raw=rd_mem(addr,8);
                    uint64_t nextoff, val;
                    if(seg->pointer_format==2||seg->pointer_format==6){ /* DYLD_CHAINED_PTR_64 / _OFFSET */
                        int bind=(raw>>63)&1; nextoff=((raw>>51)&0xFFF)*4;
                        if(bind){ uint32_t ord=raw&0xFFFFFF; int64_t ad=(raw>>24)&0xFF; val=import_vals[ord]+ad; }
                        else { uint64_t tgt=raw&0xFFFFFFFFFULL; uint64_t high8=(raw>>36)&0xFF; val=(high8<<56)|(((tgt+g_slide)&0xFFFFFFFFFULL)); if(seg->pointer_format==6) val=g_image_actual+tgt; }
                    } else { /* ARM64E family formats 1,9,12 */
                        int auth=(raw>>63)&1, bind=(raw>>62)&1;
                        nextoff=((raw>>51)&0x7FF)*4;
                        if(bind){
                            uint32_t ord;
                            if(seg->pointer_format==12) ord=raw&0xFFFFFF; else ord=raw&0xFFFF;
                            int64_t ad=0;
                            if(!auth){ ad=sext((raw>>32)&0x7FFFF,19); }
                            if(ord<h->imports_count) val=import_vals[ord]+ad; else val=0;
                        } else {
                            uint64_t tgt;
                            if(auth) tgt=raw&0xFFFFFFFFULL; else tgt=raw&((1ULL<<43)-1);
                            if(seg->pointer_format==1&&!auth) val=tgt+g_slide; /* vmaddr */
                            else val=g_image_actual+tgt;                    /* vm offset (9,12) or auth runtimeOffset */
                        }
                    }
                    wr_mem(addr,val,8);
                    if(!nextoff) break;
                    addr+=nextoff;
                }
            }
        }
    }
    free(import_vals); return 1;
}

static void apply_indirect_fallback(void){
    if(!g_indirect_off||!g_nsyms) return;
    uint32_t *ind=(uint32_t*)(g_file+g_slice_off+g_indirect_off);
    for(int i=0;i<g_nsections;i++){
        struct section_64 *s=g_sections[i];
        uint32_t type=s->flags&SECTION_TYPE;
        if(type!=S_SYMBOL_STUBS&&type!=S_LAZY_SYMBOL_POINTERS&&type!=S_NON_LAZY_SYMBOL_POINTERS) continue;
        uint64_t entsz = (type==S_SYMBOL_STUBS)? (s->reserved2?s->reserved2:12) : 8;
        if(!entsz) continue;
        for(uint64_t j=0;j*entsz<s->size;j++){
            uint32_t idx=s->reserved1+j; if(idx>=g_nindirect) continue;
            const char *nm=sym_name(ind[idx]); if(!*nm) continue;
            void*fn=resolve_symbol(nm);
            if(type==S_SYMBOL_STUBS){ /* stub loads via GOT slot at addr area; GOT handled by its own section */ continue; }
            uint64_t a=s->addr+g_slide+j*8; wr_mem(a,(uint64_t)(uintptr_t)fn,8);
        }
    }
}

static bool map_guest(void){
    uint64_t lo=~0ULL,hi=0;
    for(int i=0;i<g_nsegs;i++){ struct segment_command_64*s=g_segs[i]; if(!strcmp(s->segname,"__PAGEZERO")||!s->vmsize) continue; if(s->vmaddr<lo)lo=s->vmaddr; if(s->vmaddr+s->vmsize>hi)hi=s->vmaddr+s->vmsize; }
    if(hi<=lo){ fprintf(stderr,"tl-run: no loadable segments\n"); return false; }
    uint64_t span=align_up(hi-lo,0x1000);
    void *res=mmap(NULL,span,PROT_NONE,MAP_ANON|MAP_PRIVATE,-1,0);
    if(res==MAP_FAILED){ perror("tl-run: reserve guest address space"); return false; }
    g_image_actual=(uint64_t)(uintptr_t)res; g_slide=g_image_actual-g_image_pref_base;
    /* note: preferred image base may differ from lo if first seg isn't __TEXT; use lo for slide of vmaddr targets */
    g_slide=g_image_actual-lo; /* vmaddr+g_slide works for all segments since lo is min vmaddr */
    /* adjust: g_image_pref_base should be lo for rebase math */
    g_image_pref_base=lo;
    for(int i=0;i<g_nsegs;i++){
        struct segment_command_64*s=g_segs[i];
        if(!strcmp(s->segname,"__PAGEZERO")||!s->vmsize) continue;
        uint64_t actual=s->vmaddr+g_slide, sz=align_up(s->vmsize,0x1000);
        void*m=mmap((void*)(uintptr_t)actual,sz,PROT_READ|PROT_WRITE,MAP_ANON|MAP_PRIVATE|MAP_FIXED,-1,0);
        if(m==MAP_FAILED){ fprintf(stderr,"tl-run: mmap segment %s at %#llx failed: %s\n",s->segname,(unsigned long long)actual,strerror(errno)); return false; }
        if(s->filesize) memcpy((void*)(uintptr_t)actual,g_file+g_slice_off+s->fileoff,s->filesize);
        if(mprotect((void*)(uintptr_t)actual,sz,prot_of(s->initprot))){ /* keep RW on failure */ }
        add_region(actual,actual+sz);
    }
    g_entry_pref=g_entry_pref+g_slide;
    if(g_routines_init_pref) g_routines_init_pref=g_routines_init_pref+g_slide;
    return true;
}

/* ---------------- info mode ---------------- */
static int info_mode(const char*path){
    if(!load_file(path)) return 126;
    printf("file: %s\n",path);
    printf("arch: arm64 (cputype %#x subtype %#x)\n",g_hdr->cputype,g_hdr->cpusubtype);
    printf("entry: %#llx\n",(unsigned long long)g_entry_pref);
    for(int i=0;i<g_nsegs;i++){ struct segment_command_64*s=g_segs[i]; printf("  %-16s vmaddr=%#llx vmsize=%#llx fileoff=%#llx filesize=%#llx initprot=%u nsects=%u\n",s->segname,(unsigned long long)s->vmaddr,(unsigned long long)s->vmsize,(unsigned long long)s->fileoff,(unsigned long long)s->filesize,s->initprot,s->nsects); }
    printf("undefined symbols:\n");
    for(uint32_t i=0;i<g_nsyms;i++){
        struct nlist_64 *s=(void*)(g_file+g_slice_off+g_symoff+(uint64_t)i*16);
        if((s->n_type&N_TYPE)==N_UNDF) printf("  %s\n",sym_name(i));
    }
    if(g_chained_off){
        struct dyld_chained_fixups_header *h=(void*)(g_file+g_slice_off+g_chained_off);
        printf("chained fixups: %u imports\n",h->imports_count);
        for(uint32_t i=0;i<h->imports_count;i++){
            const char*nm=NULL;
            if(h->imports_format==1||h->imports_format==2){ struct dyld_chained_import *im=(void*)(g_file+g_slice_off+g_chained_off+h->imports_offset+i*(h->imports_format==1?sizeof(struct dyld_chained_import):sizeof(struct dyld_chained_import_addend))); nm=(const char*)(g_file+g_slice_off+g_chained_off+h->symbols_offset+im->name_offset); }
            else if(h->imports_format==3){ struct dyld_chained_import_addend64 *im=(void*)(g_file+g_slice_off+g_chained_off+h->imports_offset+i*sizeof(struct dyld_chained_import_addend64)); nm=(const char*)(g_file+g_slice_off+g_chained_off+h->symbols_offset+im->name_offset); }
            if(nm) printf("  import %s\n",nm);
        }
    }
    unsigned char *p=(unsigned char*)g_hdr+sizeof(*g_hdr);
    for(uint32_t i=0;i<g_hdr->ncmds;i++){ struct load_command*lc=(void*)p; if(lc->cmd==LC_LOAD_DYLIB||lc->cmd==LC_LOAD_WEAK_DYLIB||lc->cmd==LC_REEXPORT_DYLIB){ struct dylib_command*d=(void*)lc; printf("library: %s\n",(char*)d+(d->dylib.name.offset)); } p+=lc->cmdsize; }
    return 0;
}

/* ---------------- interpreter ---------------- */
static int svc_emulate(void){
    /* macOS BSD syscall trap: x16 = syscall number (SYS_xxx), args x0... */
    uint64_t nr=cpu.x[16]&0x00FFFFFFULL; /* strip macOS syscall class (0x2000000=UNIX) */
    switch(nr){
        case 1: exit((int)cpu.x[0]); /* SYS_exit */
        case 4: { long r=write((int)cpu.x[0],(void*)(uintptr_t)cpu.x[1],cpu.x[2]); cpu.x[0]=r; cpu.C=(r<0); return 0; }
        case 3: { long r=read((int)cpu.x[0],(void*)(uintptr_t)cpu.x[1],cpu.x[2]); cpu.x[0]=r; cpu.C=(r<0); return 0; }
        default: fprintf(stderr,"tl-run: unimplemented svc syscall %llu at pc=%#llx\n",(unsigned long long)nr,(unsigned long long)cpu.pc); return -1;
    }
}
static int math_fp_nargs(const char*n){
    static const char *one[]={"fabs","sqrt","cbrt","exp","exp2","log","log2","log10","sin","cos","tan","asin","acos","atan","sinh","cosh","tanh","floor","ceil","round","trunc","rint","nearbyint","erf","tgamma","expm1","log1p","fabsf","sqrtf","expf","logf","sinf","cosf","tanf","asinf","acosf","atanf","sinhf","coshf","tanhf","floorf","ceilf","roundf","truncf","rintf","erff",NULL};
    static const char *two[]={"pow","fmod","hypot","atan2","copysign","remainder","fmax","fmin","fdim","nextafter","powf","fmodf","hypotf","atan2f","copysignf","fmaxf","fminf",NULL};
    if(!strcmp(n,"fma")||!strcmp(n,"fmaf")) return 3;
    for(int i=0;one[i];i++) if(!strcmp(n,one[i])) return 1;
    for(int i=0;two[i];i++) if(!strcmp(n,two[i])) return 2;
    if(!strcmp(n,"ldexp")||!strcmp(n,"scalbn")) return 1; /* + 1 GP int arg */
    return 0;
}
static bool try_printf_fp(const char*name,void*fn,int fixed){
    const char *fam[]={"printf","fprintf","sprintf","snprintf","dprintf",NULL};
    int ok=0; for(int i=0;fam[i];i++) if(!strcmp(name,fam[i])) ok=1;
    if(!ok||fixed<1||fixed>3) return false;
    uint64_t fmtptr=cpu.x[fixed-1]; if(!fmtptr) return false;
    char fmt[2048]; int fi=0;
    for(int i=0;i<2000;i++){ char c=(char)rd_mem(fmtptr+i,1); fmt[fi++]=c; if(!c) break; }
    fmt[fi]=0;
    /* scan: require a float conversion, reject positional / %Lf */
    int hasf=0;
    for(int i=0;fmt[i];i++){
        if(fmt[i]!='%') continue;
        if(fmt[i+1]=='%'){i++;continue;}
        int j=i+1, bad=0, isL=0;
        while(fmt[j]&&strchr("-+ #0'",fmt[j])) j++;
        if(fmt[j]=='*'){j++;} else while(isdigit((unsigned char)fmt[j]))j++;
        if(fmt[j]=='$') bad=1;
        if(fmt[j]=='.'){ j++; if(fmt[j]=='*')j++; else while(isdigit((unsigned char)fmt[j]))j++; if(fmt[j]=='$')bad=1; }
        while(fmt[j]&&strchr("hljzt",fmt[j])) j++;
        if(fmt[j]=='L'){isL=1;j++;}
        char c=fmt[j];
        if(bad) return false;
        if(c&&strchr("fFeEgGaA",c)){ if(isL) return false; hasf=1; }
        if(!c) break;
        i=j;
    }
    if(!hasf) return false;
    uint64_t gp[6]={0}; for(int i=0;i<fixed&&i<6;i++) gp[i]=cpu.x[i];
    int ngp=fixed, nfp=0, ns=0, slot=0;
    unsigned __int128 fp[8]={0}; uint64_t sbuf[16]={0};
    uint64_t *gs=(uint64_t*)(uintptr_t)cpu.sp;
    #define GP_OR_STACK(v) do{ uint64_t _v=(v); if(ngp<6) gp[ngp++]=_v; else if(ns<16) sbuf[ns++]=_v; }while(0)
    for(int i=0;fmt[i];i++){
        if(fmt[i]!='%') continue;
        if(fmt[i+1]=='%'){i++;continue;}
        int j=i+1;
        while(fmt[j]&&strchr("-+ #0'",fmt[j])) j++;
        if(fmt[j]=='*'){ GP_OR_STACK(gs[slot++]); j++; } else while(isdigit((unsigned char)fmt[j]))j++;
        if(fmt[j]=='.'){ j++; if(fmt[j]=='*'){GP_OR_STACK(gs[slot++]);j++;} else while(isdigit((unsigned char)fmt[j]))j++; }
        while(fmt[j]&&strchr("hljzt",fmt[j])) j++;
        if(fmt[j]=='L') j++;
        char c=fmt[j];
        if(!c) break;
        if(strchr("fFeEgGaA",c)){
            uint64_t v=gs[slot++];
            if(nfp<8) fp[nfp++]=v; else if(ns<16) sbuf[ns++]=v;
        } else if(strchr("diouxXcspn",c)){
            GP_OR_STACK(gs[slot++]);
        }
        i=j;
    }
    #undef GP_OR_STACK
    if(g_trace_imports) fprintf(stderr,"tl-run: FP variadic host call %s nfp=%d ns=%d\n",name,nfp,ns);
    long r=tl_host_call_fp(fn,gp[0],gp[1],gp[2],gp[3],gp[4],gp[5],fp,nfp,sbuf,ns,NULL);
    cpu.x[0]=(uint64_t)r; cpu.pc=strip_pac(cpu.x[30]);
    return true;
}
typedef struct ThreadCtx {
    pthread_t host;
    uint64_t guest_start, arg, retval;
    int detached;
    struct ThreadCtx *next;
} ThreadCtx;
static ThreadCtx *g_threads=NULL;
static pthread_mutex_t g_threads_lock = PTHREAD_MUTEX_INITIALIZER;
static void thread_map_remove_locked(ThreadCtx *ctx){
    ThreadCtx **pp=&g_threads;
    while(*pp){ if(*pp==ctx){ *pp=ctx->next; return; } pp=&(*pp)->next; }
}
/* ---- objc_msgSend bridging: canonical SEL + signature-driven marshaling ---- */
typedef void *(*tl_selreg_fn)(const char*);
typedef void *(*tl_objclass_fn)(void*);
typedef void *(*tl_getmeth_fn)(void*, void*);
typedef const char *(*tl_getenc_fn)(void*);
typedef const char *(*tl_sizealign_fn)(const char*, unsigned long*, unsigned long*);
static tl_selreg_fn p_sel_registerName_fn;
static tl_objclass_fn p_object_getClass_fn;
static tl_getmeth_fn p_getinst_fn, p_getcls_fn;
static tl_getenc_fn p_getenc_fn;
static tl_sizealign_fn p_sizealign_fn;
static int objc_rt_ready=0, objc_rt_tried=0;
static int objc_rt_init(void){
    if(objc_rt_ready) return 1; if(objc_rt_tried) return 0; objc_rt_tried=1;
    void *lo=dlopen("/usr/lib/libobjc.A.dylib",RTLD_NOW|RTLD_GLOBAL); if(!lo) return 0;
    p_sel_registerName_fn=(tl_selreg_fn)dlsym(lo,"sel_registerName");
    p_object_getClass_fn=(tl_objclass_fn)dlsym(lo,"object_getClass");
    p_getinst_fn=(tl_getmeth_fn)dlsym(lo,"class_getInstanceMethod");
    p_getcls_fn=(tl_getmeth_fn)dlsym(lo,"class_getClassMethod");
    p_getenc_fn=(tl_getenc_fn)dlsym(lo,"method_getTypeEncoding");
    void *cf=dlopen("/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation",RTLD_NOW|RTLD_GLOBAL);
    if(cf) p_sizealign_fn=(tl_sizealign_fn)dlsym(cf,"NSGetSizeAndAlignment");
    if(p_sel_registerName_fn&&p_object_getClass_fn&&p_getinst_fn&&p_getenc_fn&&p_sizealign_fn){ objc_rt_ready=1; return 1; }
    return 0;
}
static const char* objc_skip_quals(const char*p){ while(*p && strchr("rnNoORV",*p)) p++; return p; }
static const char* objc_skip_digits(const char*p){ while(isdigit((unsigned char)*p)) p++; return p; }
static const char* objc_type_end(const char*p){
    p=objc_skip_quals(p);
    if(!*p) return p;
    if(*p=='{'||*p=='['){ char open=*p, close=open=='{'?'}':']'; int depth=0; while(*p){ if(*p==open)depth++; else if(*p==close){depth--; if(!depth){p++;break;}} p++; } return p; }
    if(*p=='^') return objc_type_end(p+1);
    if(*p=='"'){ p++; while(*p&&*p!='"')p++; if(*p)p++; return p; }
    return p+1;
}
typedef struct { int is_struct, is_fp_hfa, scalar_fp, fp_leaves, all_double, all_float; unsigned long size; } ObjCType;
static void objc_classify(const char*p, ObjCType*ti){
    memset(ti,0,sizeof(*ti)); ti->all_double=1; ti->all_float=1;
    p=objc_skip_quals(p);
    unsigned long sz=0; p_sizealign_fn(p,&sz,NULL); ti->size=sz;
    if(p[0]!='{'){ ti->scalar_fp=(p[0]=='f'||p[0]=='d'); if(p[0]=='f')ti->all_double=0; else if(p[0]=='d')ti->all_float=0; return; }
    ti->is_struct=1; ti->is_fp_hfa=1;
    const char*eq=strchr(p,'=');
    if(!eq){ ti->is_fp_hfa=0; return; }
    const char*f=eq+1;
    while(*f && *f!='}'){
        f=objc_skip_digits(objc_skip_quals(f));
        if(*f=='}') break;
        if(*f=='"'){ f++; while(*f&&*f!='"')f++; if(*f)f++; continue; }
        if(!*f||*f=='}') break;
        ObjCType sub; objc_classify(f,&sub);
        if(sub.is_struct){
            if(!sub.is_fp_hfa) ti->is_fp_hfa=0;
            ti->fp_leaves+=sub.fp_leaves; ti->all_double&=sub.all_double; ti->all_float&=sub.all_float;
        } else if(sub.scalar_fp){
            ti->fp_leaves++; if(f[0]=='f')ti->all_double=0; else ti->all_float=0;
        } else { ti->is_fp_hfa=0; ti->all_double=0; ti->all_float=0; }
        f=objc_type_end(f);
    }
    if(!ti->fp_leaves) ti->is_fp_hfa=0;
}
static bool try_msgsend(const char*name,void*fn){
    int is_stret=strstr(name,"_stret")!=NULL;
    int is_super=strstr(name,"Super")!=NULL;
    if(!objc_rt_init()) return false;
    uint64_t recv = is_super? rd_mem(cpu.x[0],8) : cpu.x[0];
    uint64_t selguest=cpu.x[1];
    if(!selguest) return false;
    char selbuf[512]; selbuf[0]=0;
    for(int i=0;i<500;i++){ char c=(char)rd_mem(selguest+(uint64_t)i,1); selbuf[i]=c; if(!c) break; selbuf[511]=0; }
    void *hsel=p_sel_registerName_fn(selbuf);
    if(!hsel) return false;
    if(!recv){ cpu.x[0]=0; cpu.pc=strip_pac(cpu.x[30]); return true; }
    uint64_t isa=rd_mem(recv,8);
    if(in_regions(isa,1)){
        if(g_trace_imports) fprintf(stderr,"tl-run: objc_msgSend to guest-defined object sel=%s: returning nil (guest classes not yet registered)\n",selbuf);
        cpu.x[0]=0; cpu.pc=strip_pac(cpu.x[30]); return true;
    }
    void *meth=NULL;
    if(is_super){
        uint64_t sup=rd_mem(cpu.x[0]+8,8);
        meth=p_getinst_fn((void*)sup,hsel);
        if(!meth) meth=p_getcls_fn((void*)sup,hsel);
        if(!meth) meth=p_getcls_fn((void*)recv,hsel);
    } else {
        void *cls=p_object_getClass_fn((void*)recv);
        if(cls){ meth=p_getinst_fn(cls,hsel); if(!meth) meth=p_getcls_fn(cls,hsel); }
        if(!meth) meth=p_getcls_fn((void*)recv,hsel);
    }
    uint64_t *gs=(uint64_t*)(uintptr_t)cpu.sp;
    if(!meth){
        long r=tl_host_call(fn,(long)(is_super?cpu.x[0]:recv),(long)(intptr_t)hsel,cpu.x[2],cpu.x[3],cpu.x[4],cpu.x[5],gs,8);
        cpu.x[0]=(uint64_t)r; cpu.pc=strip_pac(cpu.x[30]); return true;
    }
    const char*enc_host=p_getenc_fn(meth); if(!enc_host) return false;
    char enc[1024]; snprintf(enc,sizeof(enc),"%s",enc_host);
    const char *p=objc_skip_quals(enc);
    const char *rend=objc_type_end(p);
    char retcopy[256]; size_t rl=(size_t)(rend-p); if(rl>=sizeof(retcopy)) rl=sizeof(retcopy)-1;
    memcpy(retcopy,p,rl); retcopy[rl]=0;
    p=rend;
    for(int k=0;k<2;k++){ p=objc_skip_digits(objc_skip_quals(p)); if(!*p) break; p=objc_type_end(p); }
    uint64_t gp[6]={0}; unsigned __int128 fp[8]={0};
    unsigned char stackbytes[512]={0}; int nsb=0;
    int gp_dst=0;
    if(is_stret) gp[gp_dst++]=cpu.x[8];
    gp[gp_dst++]= is_super? cpu.x[0] : recv;
    gp[gp_dst++]= (uint64_t)(uintptr_t)hsel;
    int gp_src=2, gs_idx=0, fp_src=0, fp_dst=0, varargs=0;
    while(*p){
        p=objc_skip_digits(objc_skip_quals(p));
        if(!*p) break;
        if(*p=='.'){ varargs=1; break; }
        ObjCType ti; objc_classify(p,&ti);
        const char *tend=objc_type_end(p);
        if(ti.is_struct && ti.is_fp_hfa){
            if(ti.size<=16){
                unsigned char srcb[16]={0};
                if(ti.all_float && !ti.all_double){ memcpy(srcb,&cpu.v[fp_src],16); fp_src+=1; }
                else { for(int k=0;k<ti.fp_leaves;k++){ uint64_t v=cpu.v[fp_src+k][0]; memcpy(srcb+k*8,&v,8); } fp_src+=ti.fp_leaves; }
                int slots=(int)((ti.size+15)/16);
                for(int s2=0;s2<slots&&fp_dst<8;s2++){ memcpy(&fp[fp_dst],srcb+s2*16,16); fp_dst++; }
            } else {
                for(int k=0;k<ti.fp_leaves;k++){ uint64_t v=cpu.v[fp_src++][0]; if(nsb+8<=(int)sizeof(stackbytes)){ memcpy(stackbytes+nsb,&v,8); nsb+=8; } }
            }
        } else if(!ti.is_struct && ti.scalar_fp){
            uint64_t v=cpu.v[fp_src++][0];
            if(fp_dst<8) fp[fp_dst++]=v;
            else if(nsb+8<=(int)sizeof(stackbytes)){ memcpy(stackbytes+nsb,&v,8); nsb+=8; }
        } else if(ti.is_struct && ti.size<=16){
            int slots=(int)((ti.size+7)/8);
            for(int s2=0;s2<slots;s2++){
                uint64_t v= gp_src<8? cpu.x[gp_src++] : gs[gs_idx++];
                if(gp_dst<6) gp[gp_dst++]=v;
                else if(nsb+8<=(int)sizeof(stackbytes)){ memcpy(stackbytes+nsb,&v,8); nsb+=8; }
            }
        } else if(ti.is_struct){
            if(ti.size<=(unsigned long)(sizeof(stackbytes)-nsb)) memcpy(stackbytes+nsb,(void*)(uintptr_t)cpu.sp+(size_t)gs_idx*8,ti.size<256?ti.size:256);
            nsb+=(int)(ti.size<512?ti.size:512);
            gs_idx+=(int)((ti.size+7)/8);
        } else {
            uint64_t v= gp_src<8? cpu.x[gp_src++] : gs[gs_idx++];
            if(gp_dst<6) gp[gp_dst++]=v;
            else if(nsb+8<=(int)sizeof(stackbytes)){ memcpy(stackbytes+nsb,&v,8); nsb+=8; }
        }
        p=tend;
    }
    if(varargs){
        while(gp_src<8){
            uint64_t v= gp_src<8? cpu.x[gp_src++] : gs[gs_idx++];
            if(gp_dst<6) gp[gp_dst++]=v;
            else if(nsb+8<=(int)sizeof(stackbytes)){ memcpy(stackbytes+nsb,&v,8); nsb+=8; }
        }
        while(fp_src<8&&fp_dst<8) fp[fp_dst++]=cpu.v[fp_src++][0];
    }
    if(g_trace_imports) fprintf(stderr,"tl-run: msgSend %s recv=%#llx nfp=%d nsb=%d\n",selbuf,(unsigned long long)recv,fp_dst,nsb);
    unsigned __int128 fpout=0;
    long r=tl_host_call_fp(fn,gp[0],gp[1],gp[2],gp[3],gp[4],gp[5],fp,fp_dst,(uint64_t*)stackbytes,(nsb+7)/8,&fpout);
    cpu.x[0]=(uint64_t)r;
    {
        ObjCType rti; objc_classify(retcopy,&rti);
        const char *rc=objc_skip_quals(retcopy);
        if(!rti.is_struct && rc[0]=='f'){ cpu.v[0][0]=(uint32_t)fpout; cpu.v[0][1]=0; }
        else if(!rti.is_struct && rc[0]=='d'){ memcpy(cpu.v[0],&fpout,8); cpu.v[0][1]=0; }
        else if(rti.is_struct && rti.is_fp_hfa && rti.size<=16){ memcpy(cpu.v[0],&fpout,16); }
    }
    cpu.pc=strip_pac(cpu.x[30]);
    return true;
}
/* ---- guest atexit/__cxa_atexit handling (never register guest fns with host) ---- */
typedef struct AtexitNode { uint64_t fn, arg, dso; struct AtexitNode *next; } AtexitNode;
static AtexitNode *g_atexit_list=NULL;
static pthread_mutex_t g_atexit_lock = PTHREAD_MUTEX_INITIALIZER;
static _Thread_local unsigned char *g_handler_stack=NULL;
static void atexit_push(uint64_t fn,uint64_t arg,uint64_t dso){
    AtexitNode *n=malloc(sizeof(*n)); n->fn=fn; n->arg=arg; n->dso=dso;
    pthread_mutex_lock(&g_atexit_lock); n->next=g_atexit_list; g_atexit_list=n; pthread_mutex_unlock(&g_atexit_lock);
}
static int ensure_handler_stack(void){
    if(g_handler_stack) return 1;
    size_t ssz=8*1024*1024;
    g_handler_stack=mmap(NULL,ssz,PROT_READ|PROT_WRITE,MAP_ANON|MAP_PRIVATE,-1,0);
    return g_handler_stack!=MAP_FAILED;
}
static int64_t run_guest_fn2(uint64_t fn,uint64_t a0,uint64_t a1){
    if(!ensure_handler_stack()) return 0;
    Cpu saved; memcpy(&saved,&cpu,sizeof(cpu));
    memset(&cpu,0,sizeof(cpu));
    cpu.sp=((uint64_t)(uintptr_t)g_handler_stack+8*1024*1024) & ~15ULL;
    cpu.pc=fn; cpu.x[0]=a0; cpu.x[1]=a1; cpu.x[30]=0;
    (void)run_interp();
    int64_t r=(int64_t)cpu.x[0];
    memcpy(&cpu,&saved,sizeof(cpu));
    return r;
}
static void run_guest_handler(uint64_t fn,uint64_t arg){ (void)run_guest_fn2(fn,arg,0); }
static void drain_atexit_filtered(uint64_t dso_filter){
    for(;;){
        AtexitNode *node=NULL;
        pthread_mutex_lock(&g_atexit_lock);
        AtexitNode **pp=&g_atexit_list;
        while(*pp){
            if(dso_filter==0 || (*pp)->dso==dso_filter){ node=*pp; *pp=node->next; break; }
            pp=&(*pp)->next;
        }
        pthread_mutex_unlock(&g_atexit_lock);
        if(!node) break;
        run_guest_handler(node->fn,node->arg);
        free(node);
    }
}
static _Thread_local uint64_t tls_qsort_compar=0;
static int guest_qsort_thunk(const void *a,const void *b){
    return (int)(int32_t)run_guest_fn2(tls_qsort_compar,(uint64_t)(uintptr_t)a,(uint64_t)(uintptr_t)b);
}
static pthread_mutex_t g_pthread_once_lock = PTHREAD_MUTEX_INITIALIZER;
static _Thread_local int tl_once_depth=0;
static void host_call_dispatch(const char*name,void*fn){
    if(!strcmp(name,"NSGetExecutablePath")){
        char *buf=(char*)(uintptr_t)cpu.x[0]; uint32_t *szp=(uint32_t*)(uintptr_t)cpu.x[1];
        size_t need=g_guest_exec_path?strlen(g_guest_exec_path)+1:0;
        if(!buf||!szp||*szp<need){ if(szp)*szp=(uint32_t)need; cpu.x[0]=(uint64_t)-1; }
        else { memcpy(buf,g_guest_exec_path,need); *szp=(uint32_t)need; cpu.x[0]=0; }
        cpu.pc=strip_pac(cpu.x[30]); return;
    }
    if(!strcmp(name,"dyld_get_image_name")){
        cpu.x[0]= (cpu.x[0]==0 && g_guest_exec_path)? (uint64_t)(uintptr_t)g_guest_exec_path : 0;
        cpu.pc=strip_pac(cpu.x[30]); return;
    }
    if(!strcmp(name,"dyld_get_image_header")){
        cpu.x[0]= (cpu.x[0]==0)? g_guest_image_actual : 0;
        cpu.pc=strip_pac(cpu.x[30]); return;
    }
    if(!strcmp(name,"dyld_get_image_vmaddr_slide")){
        cpu.x[0]= (cpu.x[0]==0)? g_slide : 0;
        cpu.pc=strip_pac(cpu.x[30]); return;
    }
    if(!strcmp(name,"dyld_image_count")){
        cpu.x[0]=(uint64_t)(1+g_dep_images_count);
        cpu.pc=strip_pac(cpu.x[30]); return;
    }
    if(!strcmp(name,"proc_pidpath")){
        if((int)(int32_t)cpu.x[0]==getpid() && g_guest_exec_path){
            char *buf=(char*)(uintptr_t)cpu.x[1]; size_t bufsz=cpu.x[2];
            size_t need=strlen(g_guest_exec_path)+1;
            if(buf&&bufsz>=need){ memcpy(buf,g_guest_exec_path,need); cpu.x[0]=need-1; }
            else cpu.x[0]=(uint64_t)-1;
            cpu.pc=strip_pac(cpu.x[30]); return;
        }
    }
    if(!strcmp(name,"sysctlbyname")){
        char nm[128]; nm[0]=0;
        if(cpu.x[0]) for(int i=0;i<120;i++){ char c=(char)rd_mem(cpu.x[0]+(uint64_t)i,1); nm[i]=c; if(!c)break; nm[127]=0; }
        const char *sval=NULL; int64_t ival=0; int kind=0; /*1 str 2 i32 4 enoent*/
        if(!strcmp(nm,"hw.machine")||!strcmp(nm,"hw.machine_arch")||!strcmp(nm,"hw.cpu64bit_capable")){ if(nm[15]=='6'&&nm[16]=='4'){ival=1;kind=2;} else {sval="arm64";kind=1;} }
        else if(!strcmp(nm,"hw.optional.arm64")||!strcmp(nm,"hw.optional.neon")||!strcmp(nm,"hw.optional.floatingpoint")){ ival=1; kind=2; }
        else if(!strcmp(nm,"hw.cputype")){ ival=0x0100000C; kind=2; }
        else if(!strcmp(nm,"hw.cpusubtype")){ ival=0; kind=2; }
        else if(!strncmp(nm,"hw.optional.sse",15)||!strncmp(nm,"hw.optional.avx",15)||!strncmp(nm,"machdep.cpu.",12)||!strncmp(nm,"kern.crypto.",12)){ kind=4; }
        if(kind){
            uint64_t oldp=cpu.x[1]; uint64_t *oldlenp=(uint64_t*)(uintptr_t)cpu.x[2];
            if(kind==4){ errno=ENOENT; cpu.x[0]=(uint64_t)-1; cpu.pc=strip_pac(cpu.x[30]); return; }
            size_t need= kind==1? strlen(sval)+1 : 4;
            if(!oldp){ if(oldlenp)*oldlenp=need; cpu.x[0]=0; cpu.pc=strip_pac(cpu.x[30]); return; }
            if(!oldlenp||*oldlenp<need){ if(oldlenp)*oldlenp=need; errno=ENOMEM; cpu.x[0]=(uint64_t)-1; cpu.pc=strip_pac(cpu.x[30]); return; }
            if(kind==1) memcpy((void*)(uintptr_t)oldp,sval,need);
            else { uint32_t v=(uint32_t)ival; memcpy((void*)(uintptr_t)oldp,&v,4); }
            *oldlenp=need; cpu.x[0]=0; cpu.pc=strip_pac(cpu.x[30]); return;
        }
        /* else fall through to generic host call */
    }
    if(!strcmp(name,"pthread_once")){
        /* per-control shadow state; never write guest control memory */
        static struct { uint64_t ctrl; int done; } once_shadow[1024];
        static int nshadow=0;
        uint64_t ctrl=cpu.x[0];
        if(tl_once_depth==0) pthread_mutex_lock(&g_pthread_once_lock);
        tl_once_depth++;
        int done=0;
        for(int i=0;i<nshadow;i++) if(once_shadow[i].ctrl==ctrl){ done=once_shadow[i].done; break; }
        if(!done && rd_mem(ctrl,8)==2){ done=2; }
        if(!done){
            run_guest_handler(cpu.x[1],0);
            if(nshadow<1024){ once_shadow[nshadow].ctrl=ctrl; once_shadow[nshadow].done=1; nshadow++; }
        } else if(nshadow<1024){
            int found=0; for(int i=0;i<nshadow;i++) if(once_shadow[i].ctrl==ctrl) found=1;
            if(!found && done==2){ once_shadow[nshadow].ctrl=ctrl; once_shadow[nshadow].done=1; nshadow++; }
        }
        if(--tl_once_depth==0) pthread_mutex_unlock(&g_pthread_once_lock);
        cpu.x[0]=0; cpu.pc=strip_pac(cpu.x[30]); return;
    }
    if(!strcmp(name,"qsort")){
        tls_qsort_compar=cpu.x[3];
        qsort((void*)(uintptr_t)cpu.x[0],(size_t)cpu.x[1],(size_t)cpu.x[2],guest_qsort_thunk);
        cpu.x[0]=0; cpu.pc=strip_pac(cpu.x[30]); return;
    }
    if(!strcmp(name,"bsearch")){
        uint64_t key=cpu.x[0], base=cpu.x[1], n=cpu.x[2], sz=cpu.x[3], compar=cpu.x[4];
        uint64_t lo=0, hi=n, found=0;
        while(lo<hi){
            uint64_t mid=lo+(hi-lo)/2;
            int c=(int)(int32_t)run_guest_fn2(compar,key,base+mid*sz);
            if(c==0){ found=base+mid*sz; break; }
            else if(c<0) hi=mid; else lo=mid+1;
        }
        cpu.x[0]=found; cpu.pc=strip_pac(cpu.x[30]); return;
    }
    if(!strcmp(name,"mmap")){
        long r=tl_host_call(fn,cpu.x[0],cpu.x[1],cpu.x[2],cpu.x[3],cpu.x[4],cpu.x[5],NULL,0);
        if(r!=(long)-1 && r>0) add_region((uint64_t)r,(uint64_t)r+cpu.x[1]);
        cpu.x[0]=(uint64_t)r; cpu.pc=strip_pac(cpu.x[30]); return;
    }
    if(!strcmp(name,"atexit")){ atexit_push(cpu.x[0],0,0); cpu.x[0]=0; cpu.pc=strip_pac(cpu.x[30]); return; }
    if(!strcmp(name,"__cxa_atexit")){ atexit_push(cpu.x[0],cpu.x[1],cpu.x[2]); cpu.x[0]=0; cpu.pc=strip_pac(cpu.x[30]); return; }
    if(!strcmp(name,"__cxa_finalize")){ drain_atexit_filtered(cpu.x[0]); cpu.x[0]=0; cpu.pc=strip_pac(cpu.x[30]); return; }
    if(!strcmp(name,"exit")){
        int code=(int)(int32_t)cpu.x[0];
        drain_atexit_filtered(0);
        fflush(NULL);
        _exit(code);
    }
    if(!strcmp(name,"_exit")||!strcmp(name,"_Exit")){ _exit((int)(int32_t)cpu.x[0]); }
    if(!strcmp(name,"objc_msgSend")||!strcmp(name,"objc_msgSend_stret")||!strcmp(name,"objc_msgSendSuper")||!strcmp(name,"objc_msgSendSuper_stret")){
        if(try_msgsend(name,fn)) return;
    }
    if(!strcmp(name,"pthread_create")){
        uint64_t out_thread=cpu.x[0], attr=cpu.x[1];
        if(attr && g_trace_imports) fprintf(stderr,"tl-run: pthread_create attr %#llx ignored (host defaults used)\n",(unsigned long long)attr);
        ThreadCtx *ctx=calloc(1,sizeof(*ctx));
        ctx->guest_start=cpu.x[2]; ctx->arg=cpu.x[3];
        pthread_mutex_lock(&g_threads_lock); ctx->next=g_threads; g_threads=ctx; pthread_mutex_unlock(&g_threads_lock);
        pthread_t ht=NULL;
        int rc=pthread_create(&ht,NULL,guest_thread_entry,ctx);
        pthread_mutex_lock(&g_threads_lock); ctx->host=ht; pthread_mutex_unlock(&g_threads_lock);
        if(rc==0 && out_thread) wr_mem(out_thread,(uint64_t)(uintptr_t)ht,8);
        cpu.x[0]=(uint64_t)rc; cpu.pc=strip_pac(cpu.x[30]); return;
    }
    if(!strcmp(name,"pthread_join")){
        pthread_t ht=(pthread_t)(uintptr_t)cpu.x[0];
        void *retv=NULL;
        int rc=pthread_join(ht,&retv);
        if(rc==0){
            if(cpu.x[1]) wr_mem(cpu.x[1],(uint64_t)(uintptr_t)retv,8);
            pthread_mutex_lock(&g_threads_lock);
            ThreadCtx *found=NULL;
            for(ThreadCtx *c=g_threads;c;c=c->next) if(c->host==ht){ found=c; break; }
            if(found) thread_map_remove_locked(found);
            pthread_mutex_unlock(&g_threads_lock);
            free(found);
        }
        cpu.x[0]=(uint64_t)rc; cpu.pc=strip_pac(cpu.x[30]); return;
    }
    if(!strcmp(name,"pthread_detach")){
        pthread_t ht=(pthread_t)(uintptr_t)cpu.x[0];
        int rc=pthread_detach(ht);
        if(rc==0){
            pthread_mutex_lock(&g_threads_lock);
            for(ThreadCtx *c=g_threads;c;c=c->next) if(c->host==ht){ c->detached=1; break; }
            pthread_mutex_unlock(&g_threads_lock);
        }
        cpu.x[0]=(uint64_t)rc; cpu.pc=strip_pac(cpu.x[30]); return;
    }
    if(!strcmp(name,"pthread_self")){ cpu.x[0]=(uint64_t)(uintptr_t)pthread_self(); cpu.pc=strip_pac(cpu.x[30]); return; }
    if(!strcmp(name,"pthread_equal")){ cpu.x[0]=(cpu.x[0]==cpu.x[1])?1:0; cpu.pc=strip_pac(cpu.x[30]); return; }
    if(!strcmp(name,"pthread_exit")){ pthread_exit((void*)(uintptr_t)cpu.x[0]); }
    if(!strcmp(name,"readdir")){
        /* Host readdir may return kernel-layout entries (name@8) to this
           process while arm64 guests expect dirent64 (name@21). Translate. */
        void *dirp=(void*)(uintptr_t)cpu.x[0];
        long r=tl_host_call(fn,cpu.x[0],0,0,0,0,0,NULL,0);
        if(!r){ cpu.x[0]=0; cpu.pc=strip_pac(cpu.x[30]); return; }
        unsigned char *ke=(unsigned char*)(uintptr_t)r;
        size_t nlen8=0; while(nlen8<256 && ke[8+nlen8]) nlen8++;
        uint16_t reclen_k=(uint16_t)ke[4]|((uint16_t)ke[5]<<8);
        int is_kernel = reclen_k>=8 && reclen_k<=1024 && ke[6]<=15 && ke[7]==nlen8 && nlen8>0;
        if(!is_kernel){ cpu.x[0]=(uint64_t)r; cpu.pc=strip_pac(cpu.x[30]); return; }
        static struct { void *dir; unsigned char *buf; } *dmap=NULL;
        static int dnmap=0, dcap=0;
        static pthread_mutex_t dlock = PTHREAD_MUTEX_INITIALIZER;
        unsigned char *buf=NULL;
        pthread_mutex_lock(&dlock);
        for(int i=0;i<dnmap;i++) if(dmap[i].dir==dirp){ buf=dmap[i].buf; break; }
        if(!buf){
            if(dnmap==dcap){ dcap=dcap?dcap*2:16; dmap=realloc(dmap,dcap*sizeof(*dmap)); }
            buf=malloc(600); dmap[dnmap].dir=dirp; dmap[dnmap].buf=buf; dnmap++;
        }
        pthread_mutex_unlock(&dlock);
        memset(buf,0,600);
        uint64_t ino=(uint64_t)(ke[0]|ke[1]<<8|ke[2]<<16|(uint32_t)ke[3]<<24);
        memcpy(buf,&ino,8);
        uint16_t reclen64=(uint16_t)((21+nlen8+1+7)&~7);
        memcpy(buf+16,&reclen64,2);
        uint16_t namlen64=(uint16_t)nlen8;
        memcpy(buf+18,&namlen64,2);
        buf[20]=ke[6];
        memcpy(buf+21,ke+8,nlen8+1);
        cpu.x[0]=(uint64_t)(uintptr_t)buf; cpu.pc=strip_pac(cpu.x[30]); return;
    }
    if(!strcmp(name,"dlsym")){
        char buf[256]; uint64_t sp=cpu.x[1];
        for(int i=0;i<255;i++){ char c=(char)rd_mem(sp+i,1); buf[i]=c; if(!c) break; buf[255]=0; }
        void *r=resolve_symbol(buf);
        cpu.x[0]=(uint64_t)(uintptr_t)r; cpu.pc=strip_pac(cpu.x[30]); return;
    }
    int mnfp=math_fp_nargs(name);
    if(mnfp){
        unsigned __int128 fp[8]={0}; for(int i=0;i<mnfp;i++) fp[i]=cpu.v[i][0];
        uint64_t *sargs=NULL; long ns=0;
        if(in_regions(cpu.sp,64)){ sargs=(uint64_t*)(uintptr_t)cpu.sp; ns=8; }
        unsigned __int128 out=0;
        if(g_trace_imports) fprintf(stderr,"tl-run: FP host call %s nfp=%d\n",name,mnfp);
        long r=tl_host_call_fp(fn,cpu.x[0],cpu.x[1],cpu.x[2],cpu.x[3],cpu.x[4],cpu.x[5],fp,mnfp,sargs,ns,&out);
        cpu.x[0]=(uint64_t)r; memcpy(cpu.v[0],&out,16);
        cpu.pc=strip_pac(cpu.x[30]); return;
    }
    { int fx=-1; if(variadic_fixed(name,&fx) && try_printf_fp(name,fn,fx)) return; }
    uint64_t a[6]; for(int i=0;i<6;i++) a[i]=cpu.x[i];
    uint64_t sbuf[16]={0}; uint64_t *sargs=NULL; long ns=0;
    int fixed=-1;
    if(variadic_fixed(name,&fixed)){
        /* Darwin arm64 variadic: varargs are all on the stack in 8-byte slots */
        uint64_t *gs=(uint64_t*)(uintptr_t)cpu.sp;
        for(int i=fixed;i<6;i++) a[i]=gs[i-fixed];
        int rem=6-fixed; if(rem<0)rem=0;
        for(int i=0;i<8;i++) sbuf[i]=gs[rem+i];
        sargs=sbuf; ns=8;
        if(g_trace_imports) fprintf(stderr,"tl-run: variadic host call %s fixed=%d args0=%#llx stack0=%#llx\n",name,fixed,(unsigned long long)a[0],(unsigned long long)sbuf[0]);
    } else {
        /* non-variadic: stack args (7th+) live at [sp] on guest stack */
        if(in_regions(cpu.sp,64)){ sargs=(uint64_t*)(uintptr_t)cpu.sp; ns=8; }
    }
    uint64_t ret_pc=cpu.x[30];
    if(g_trace_imports) fprintf(stderr,"tl-run: call %s(%#llx,%#llx,%#llx,%#llx) -> ret %#llx\n",name,(unsigned long long)a[0],(unsigned long long)a[1],(unsigned long long)a[2],(unsigned long long)a[3],(unsigned long long)ret_pc);
    long r=tl_host_call(fn,a[0],a[1],a[2],a[3],a[4],a[5],sargs,ns);
    cpu.x[0]=(uint64_t)r;
    cpu.pc=strip_pac(ret_pc);
}
static float gv_s(int r){ uint32_t b=(uint32_t)cpu.v[r][0]; float f; memcpy(&f,&b,4); return f; }
static double gv_d(int r){ double d; memcpy(&d,&cpu.v[r][0],8); return d; }
static void sv_s(int r,float f){ uint32_t b; memcpy(&b,&f,4); cpu.v[r][0]=b; cpu.v[r][1]=0; }
static void sv_d(int r,double d){ memcpy(&cpu.v[r][0],&d,8); cpu.v[r][1]=0; }
static uint64_t fp_to_int(double v,int sf,int unsig,int rmode){
    if(isnan(v)) return 0;
    double rv = rmode==0?nearbyint(v):rmode==1?ceil(v):rmode==2?floor(v):rmode==4?round(v):trunc(v);
    if(unsig){
        if(sf){ if(rv>=18446744073709551616.0) return ~0ULL; if(rv<=0) return 0; return (uint64_t)rv; }
        if(rv>=4294967296.0) return 0xFFFFFFFFULL; if(rv<=0) return 0; return (uint32_t)rv;
    }
    if(sf){ if(rv>=9223372036854775808.0) return (uint64_t)INT64_MAX; if(rv<=-9223372036854775809.0) return (uint64_t)INT64_MIN; return (uint64_t)(int64_t)rv; }
    if(rv>=2147483648.0) return 0x7FFFFFFF; if(rv<=-2147483649.0) return 0x80000000u; return (uint32_t)(int32_t)rv;
}
static int run_interp(void){
    uint64_t steps=0;
    struct sigaction sa; memset(&sa,0,sizeof(sa)); sa.sa_sigaction=fault_handler; sa.sa_flags=SA_SIGINFO|SA_ONSTACK;
    sigaction(SIGSEGV,&sa,NULL); sigaction(SIGBUS,&sa,NULL);
    while(1){
        if(cpu.pc==0) break;
        const char *imp=import_name_for_pc(cpu.pc);
        void *imp_fn=(void*)(uintptr_t)cpu.pc;
        if(!imp && (cpu.pc&1)){
            imp=import_name_for_pc(cpu.pc-1);
            if(imp){
                /* tagged pointer: call the canonical registered fn, NOT pc&~1
                   (shared-cache functions legitimately start at odd VAs) */
                pthread_mutex_lock(&g_imports_lock);
                for(int i=0;i<g_nimports;i++) if(!strcmp(g_imports[i].name,imp)){ imp_fn=g_imports[i].fn; break; }
                pthread_mutex_unlock(&g_imports_lock);
                if(g_trace_imports) fprintf(stderr,"tl-run: tagged host call pc=%#llx -> import %s (%p)\n",(unsigned long long)cpu.pc,imp,imp_fn);
            }
        }
        if(imp){
            host_call_dispatch(imp,imp_fn);
            continue;
        }
        if(g_max_steps && ++steps>g_max_steps){ fprintf(stderr,"tl-run: TL_MAX_STEPS exceeded at pc=%#llx\n",(unsigned long long)cpu.pc); return 124; }
        g_cur_pc=cpu.pc;
        if(!in_regions(cpu.pc,4) && cpu.pc!=0){
            /* may be a host pointer returned by malloc etc mistakenly, or bad jump */
            {
                const char *near_name=NULL; uint64_t near_diff=~0ULL; uint64_t near_addr=0;
                pthread_mutex_lock(&g_imports_lock);
                for(int i=0;i<g_nimports;i++){ uint64_t fa=(uint64_t)(uintptr_t)g_imports[i].fn; if(fa&&fa<=cpu.pc&&cpu.pc-fa<near_diff){ near_diff=cpu.pc-fa; near_name=g_imports[i].name; near_addr=fa; } }
                pthread_mutex_unlock(&g_imports_lock);
                fprintf(stderr,"tl-run: pc=%#llx is not in guest memory (bad jump / unsupported host callback) lr=%#llx x16=%#llx x17=%#llx nearest_import=%s+%#llx (%#llx)\n",(unsigned long long)cpu.pc,(unsigned long long)cpu.x[30],(unsigned long long)cpu.x[16],(unsigned long long)cpu.x[17],near_name?near_name:"?",(unsigned long long)near_diff,(unsigned long long)near_addr);
            }
            return 126;
        }
        uint32_t insn=(uint32_t)rd_mem(cpu.pc,4);
        if(g_trace) fprintf(stderr,"pc=%#llx insn=%08x x0=%#llx x1=%#llx x8=%#llx x9=%#llx x16=%#llx x30=%#llx sp=%#llx v0lo=%#llx v0hi=%#llx v1lo=%#llx v2lo=%#llx\n",(unsigned long long)cpu.pc,insn,(unsigned long long)cpu.x[0],(unsigned long long)cpu.x[1],(unsigned long long)cpu.x[8],(unsigned long long)cpu.x[9],(unsigned long long)cpu.x[16],(unsigned long long)cpu.x[30],(unsigned long long)cpu.sp,(unsigned long long)cpu.v[0][0],(unsigned long long)cpu.v[0][1],(unsigned long long)cpu.v[1][0],(unsigned long long)cpu.v[2][0]);
        uint64_t pc=cpu.pc, next=pc+4;
        int sf3123 = (insn>>31)&1; (void)sf3123;
        /* HINT / barriers / PAC hint-space (incl. BTI): no-op */
        if((insn&0xFFFFF000)==0xD5032000 || (insn&0xFFFFF000)==0xD5033000){ cpu.pc=next; continue; }
        /* MRS/MSR/SYS: ignore (register reads as 0) */
        if((insn&0xFFC00000)==0xD5000000){ cpu.pc=next; continue; }
        /* SVC */
        if((insn&0xFFE0001F)==0xD4000001){ if(svc_emulate()<0) return 126; cpu.pc=next; continue; }
        if((insn&0xFFE0001F)==0xD4200000){ fprintf(stderr,"tl-run: BRK at pc=%#llx\n",(unsigned long long)pc); return 126; }
        if((insn&0xFFE0001F)==0xD4400000){ fprintf(stderr,"tl-run: HLT at pc=%#llx\n",(unsigned long long)pc); return 126; }

        /* ADR / ADRP */
        if((insn&0x9F000000)==0x10000000 || (insn&0x9F000000)==0x90000000){
            int op=(insn>>31)&1, rd=insn&31;
            int64_t imm=sext((((insn>>5)&0x7FFFF)<<2)|((insn>>29)&3),21); /* immhi:immlo */
            uint64_t v= op ? ((pc&~0xFFFULL)+(uint64_t)(imm<<12)) : (pc+(uint64_t)imm);
            set_reg(rd,1,0,v); cpu.pc=next; continue;
        }
        /* B / BL */
        if((insn&0x7C000000)==0x14000000){
            int64_t imm=sext(insn&0x3FFFFFF,26)<<2;
            if((insn>>31)&1) cpu.x[30]=next;
            cpu.pc=pc+imm; continue;
        }
        /* B.cond */
        if((insn&0xFF000010)==0x54000000){
            int64_t imm=sext((insn>>5)&0x7FFFF,19)<<2;
            cpu.pc= cond_true(insn&15)? pc+imm:next; continue;
        }
        /* CBZ/CBNZ */
        if((insn&0x7F000000)==0x34000000 || (insn&0x7F000000)==0x35000000){
            int sf=(insn>>31)&1, nz=(insn>>24)&1, rt=insn&31;
            int64_t imm=sext((insn>>5)&0x7FFFF,19)<<2;
            bool z=(get_reg(rt,sf,0)==0);
            cpu.pc= ((nz? !z:z)? pc+imm:next); continue;
        }
        /* TBZ/TBNZ */
        if((insn&0x7F000000)==0x36000000 || (insn&0x7F000000)==0x37000000){
            int nz=(insn>>24)&1; int bit=(((insn>>31)&1)<<5)|((insn>>19)&31);
            int64_t imm=sext((insn>>5)&0x3FFF,14)<<2; int rt=insn&31;
            bool b=(cpu.x[rt]>>bit)&1;
            cpu.pc= ((nz?b:!b)? pc+imm:next); continue;
        }
        /* Branch-authenticated branches (arm64e): strip PAC, ignore diversity */
        if(((insn>>24)&0xFF)==0xD7 && ((insn>>22)&1)==0){
            int rn=(insn>>5)&31;
            if((insn>>21)&1) cpu.x[30]=next; /* BLRAA */
            cpu.pc=strip_pac(cpu.x[rn]); continue;
        }
        if(((insn>>24)&0xFF)==0xD6 && ((insn>>21)&7)==0 && ((insn>>5)&31)!=0 && (insn&31)==31 && ((insn>>10)&63)==2){
            int rn=(insn>>5)&31;
            if(((insn>>21)&1)) cpu.x[30]=next;
            cpu.pc=strip_pac(cpu.x[rn]); continue;
        }
        if((insn>>16)==0xD65F && ((insn>>5)&31)==31 && (insn&31)==31 && ((insn>>12)&15)==0){
            cpu.pc=strip_pac(cpu.x[30]); continue; /* RETAA / RETAB */
        }
        /* BR / BLR / RET */
        if((insn&0xFFFFFC1F)==0xD61F0000 || (insn&0xFFFFFC1F)==0xD63F0000 || (insn&0xFFFFFC1F)==0xD65F0000){
            int rn=(insn>>5)&31; uint64_t tgt=cpu.x[rn];
            if((insn&0xFFFFFC1F)==0xD63F0000) cpu.x[30]=next;
            if((insn&0xFFFFFC1F)==0xD65F0000 && rn==31) tgt=cpu.x[30];
            cpu.pc=strip_pac(tgt); continue;
        }
        /* ADD/SUB immediate */
        if((insn&0x1F000000)==0x11000000){
            int sf=(insn>>31)&1, sub=(insn>>30)&1, S=(insn>>29)&1, sh=(insn>>22)&3;
            uint32_t imm=(insn>>10)&0xFFF; if(sh==1) imm<<=12; else if(sh>1) goto undef;
            int rn=(insn>>5)&31, rd=insn&31;
            uint64_t a=get_reg(rn,sf,1);
            uint64_t r=do_add(a,imm,sf,S,sub);
            if(!(S&&rd==31)) set_reg(rd,sf,1,r);
            cpu.pc=next; continue;
        }
        /* Logical immediate */
        if(((insn>>23)&0x3F)==0x24){
            int sf=(insn>>31)&1, opc=(insn>>29)&3, S=(insn>>29)&1; (void)S;
            int N=(insn>>22)&1, immr=(insn>>16)&0x3F, imms=(insn>>10)&0x3F;
            /* decode bitmask immediate */
            int len=0; { uint32_t x=N<<6|(~imms&0x3F); /* find highest set bit */ for(int i=6;i>=0;i--) if(x>>i&1){len=i;break;} }
            if(len<1) goto undef;
            int levels=(1<<len)-1, s=imms&levels, r_=immr&levels;
            int esize=1<<len;
            uint64_t welem=(1ULL<<(s+1))-1;
            /* rotate right by r_ within esize */
            if(r_) welem=(welem>>r_)|(welem<<(esize-r_));
            uint64_t maskv=0; if(sf||esize<64){ int reps=64/esize; for(int i=0;i<reps;i++) maskv|=welem<<(i*esize); }
            else maskv=welem;
            int rn=(insn>>5)&31, rd=insn&31; uint64_t a=get_reg(rn,sf,0), res=0;
            if(opc==0) res=a&maskv; else if(opc==1) res=a|maskv; else if(opc==2) res=a^maskv; else res=a&maskv;
            res&=mask_sz(sf);
            if(opc==3){ set_nz(res,sf); if(rd!=31) set_reg(rd,sf,0,res); } else set_reg(rd,sf,0,res);
            cpu.pc=next; continue;
        }
        /* Move wide */
        if(((insn>>23)&0x3F)==0x25){
            int sf=(insn>>31)&1, opc=(insn>>29)&3, hw=(insn>>21)&3;
            uint32_t imm=(insn>>5)&0xFFFF; int rd=insn&31;
            uint64_t cur=get_reg(rd,sf,0), v=0; uint64_t sh=(uint64_t)hw*16;
            if(!sf && hw>=2) goto undef;
            if(opc==2) v=(uint64_t)imm<<sh;               /* MOVZ */
            else if(opc==0) v=~((uint64_t)imm<<sh);       /* MOVN */
            else if(opc==3){ v=(cur&~(0xFFFFULL<<sh))|((uint64_t)imm<<sh); } /* MOVK */
            else goto undef;
            set_reg(rd,sf,0,v&mask_sz(sf)); cpu.pc=next; continue;
        }
        /* ADD/SUB shifted register */
        if((insn&0x1F200000)==0x0B000000){
            int sf=(insn>>31)&1, sub=(insn>>30)&1, S=(insn>>29)&1, shift=(insn>>22)&3;
            int rm=(insn>>16)&31, amt=(insn>>10)&0x3F, rn=(insn>>5)&31, rd=insn&31;
            uint64_t b=get_reg(rm,sf,0);
            if(!sf) amt&=31;
            if(shift==0) b<<=amt; else if(shift==1) b>>=amt; else if(shift==2) b=(uint64_t)((int64_t)(sf?b:(uint32_t)b)>>amt); else goto undef;
            uint64_t r=do_add(get_reg(rn,sf,1),b,sf,S,sub);
            if(!(S&&rd==31)) set_reg(rd,sf,1,r);
            cpu.pc=next; continue;
        }
        /* ADD/SUB extended register */
        if((insn&0x1FE00000)==0x0B200000){
            int sf=(insn>>31)&1, sub=(insn>>30)&1, S=(insn>>29)&1;
            int rm=(insn>>16)&31, opt=(insn>>13)&7, amt=(insn>>10)&7, rn=(insn>>5)&31, rd=insn&31;
            uint64_t raw= rm==31?0:cpu.x[rm]; uint64_t b=0;
            switch(opt){
                case 0: b=raw&0xFF; break; case 1: b=raw&0xFFFF; break; case 2: b=raw&0xFFFFFFFFULL; break; case 3: b=raw; break;
                case 4: b=sext(raw&0xFF,8); break; case 5: b=sext(raw&0xFFFF,16); break; case 6: b=sext(raw&0xFFFFFFFFULL,32); break; case 7: b=raw; break;
            }
            b<<=amt;
            uint64_t r=do_add(get_reg(rn,sf,1),b,sf,S,sub);
            if(!(S&&rd==31)) set_reg(rd,sf,1,r);
            cpu.pc=next; continue;
        }
        /* Logical shifted register */
        if((insn&0x1F000000)==0x0A000000){
            int sf=(insn>>31)&1, opc=(insn>>29)&3, shift=(insn>>22)&3, neg=(insn>>21)&1;
            int rm=(insn>>16)&31, amt=(insn>>10)&0x3F, rn=(insn>>5)&31, rd=insn&31;
            uint64_t b=get_reg(rm,sf,0); if(!sf)amt&=31;
            if(shift==0)b<<=amt; else if(shift==1)b>>=amt; else if(shift==2)b=(uint64_t)((int64_t)(sf?b:(uint32_t)b)>>amt); else if(shift==3){ int a=amt%(sf?64:32); b=a? ((b>>a)|(b<<(64-a))) : b; if(!sf)b=(uint32_t)b; }
            if(neg)b=~b;
            uint64_t a=get_reg(rn,sf,0), res=0;
            if(opc==0)res=a&b; else if(opc==1)res=a|b; else if(opc==2)res=a^b; else res=a&b;
            res&=mask_sz(sf);
            if(opc==3){ set_nz(res,sf); if(rd!=31) set_reg(rd,sf,0,res); } else set_reg(rd,sf,0,res);
            cpu.pc=next; continue;
        }
        /* ADC/SBC */
        if((insn&0x1FE00000)==0x1A000000 || (insn&0x1FE00000)==0x3A000000){
            int sf=(insn>>31)&1, sub=(insn>>30)&1, S=(insn>>29)&1;
            int rm=(insn>>16)&31, rn=(insn>>5)&31, rd=insn&31;
            uint64_t a=get_reg(rn,sf,0), b=get_reg(rm,sf,0);
            uint64_t r = sub ? (a-b-(cpu.C?0:1)) : (a+b+(cpu.C?1:0));
            r&=mask_sz(sf);
            if(S){ /* simplified flags */ set_nz(r,sf); }
            set_reg(rd,sf,0,r); cpu.pc=next; continue;
        }
        /* CCMP/CCMN conditional compare */
        if(((insn>>21)&0xFF)==0xD2 && ((insn>>29)&1)==1){
            int sf=(insn>>31)&1, sub=(insn>>30)&1;
            int rm=(insn>>16)&31, cond=(insn>>12)&15, rn=(insn>>5)&31;
            int isimm=((insn>>10)&3)==2;
            if(cond_true(cond)){
                uint64_t b= isimm? (uint64_t)rm : get_reg(rm,sf,0);
                (void)do_add(get_reg(rn,sf,0),b,sf,1,sub);
            } else {
                int nz=insn&15; cpu.N=(nz>>3)&1; cpu.Z=(nz>>2)&1; cpu.C=(nz>>1)&1; cpu.V=nz&1;
            }
            cpu.pc=next; continue;
        }
        /* Conditional select */
        if((insn&0x1FE00000)==0x1A800000){
            int sf=(insn>>31)&1, op2=(insn>>10)&3;
            int rm=(insn>>16)&31, cond=(insn>>12)&15, rn=(insn>>5)&31, rd=insn&31;
            uint64_t a=get_reg(rn,sf,0), b=get_reg(rm,sf,0), r=0;
            bool t=cond_true(cond);
            if(op2==0) r=t?a:b;                    /* CSEL: cond ? Rn : Rm */
            else if(op2==1) r=t?a:(b+1);            /* CSINC: cond ? Rn : Rm+1 */
            else if(op2==2) r=t?(~a):b;             /* CSINV: cond ? ~Rn : Rm */
            else r=t?(uint64_t)(-(int64_t)a):b;     /* CSNEG: cond ? -Rn : Rm */
            set_reg(rd,sf,0,r&mask_sz(sf)); cpu.pc=next; continue;
        }
        /* Data-processing 2-source: UDIV/SDIV/LSLV/LSRV/ASRV/RORV */
        if((insn&0x7FE00000)==0x1AC00000){
            int sf=(insn>>31)&1, opc=(insn>>10)&0x3F;
            int rm=(insn>>16)&31, rn=(insn>>5)&31, rd=insn&31;
            uint64_t a=get_reg(rn,sf,0), b=get_reg(rm,sf,0), r=0; int bits=sf?64:32;
            if(!sf){a&=0xFFFFFFFFULL;b&=0xFFFFFFFFULL;}
            switch(opc){
                case 2: r=b? a/b:0; break; /* UDIV: encoding opcode map below corrected by bits15-10 */
                case 3: { int64_t sa=sf?(int64_t)a:(int32_t)a, sb=sf?(int64_t)b:(int32_t)b; r=sb? sa/sb:0; break; }
                case 8: r=a<<(b%bits); break; case 9: r=a>>(b%bits); break;
                case 10: r=(uint64_t)((int64_t)(sf?a:(int32_t)a)>>(b%bits)); break;
                case 11: { int s=b%bits; r=s?((a>>s)|(a<<(bits-s))):a; break; }
                default: goto undef;
            }
            set_reg(rd,sf,0,r); cpu.pc=next; continue;
        }
        /* MADD/MSUB/MUL + DP3 long (SMADDL/UMULH etc): bits28-24=11011, bits23-21 group, bit15 sub */
        if((insn&0x1F000000)==0x1B000000){
            int sf=(insn>>31)&1, grp=(insn>>21)&7, sub=(insn>>15)&1;
            int rm=(insn>>16)&31, ra=(insn>>10)&31, rn=(insn>>5)&31, rd=insn&31;
            uint64_t a=get_reg(rn,sf,0), b=get_reg(rm,sf,0), c=(ra==31)?0:get_reg(ra,sf,0);
            uint64_t r=0;
            if(grp==0){ r= sub?(c-a*b):(c+a*b); set_reg(rd,sf,0,r&mask_sz(sf)); }
            else if(grp==5){ __uint128_t p=(__uint128_t)(uint32_t)a*(uint32_t)b; r=(uint64_t)(sub?((__uint128_t)c-p):((__uint128_t)c+p)); set_reg(rd,1,0,r); }
            else if(grp==1){ __int128_t p=(__int128_t)(int32_t)a*(int32_t)b; r=(uint64_t)(sub?((__int128_t)c-p):((__int128_t)c+p)); set_reg(rd,1,0,r); }
            else if(grp==6){ r=(uint64_t)(((unsigned __int128)a*b)>>64); set_reg(rd,1,0,r); }
            else if(grp==2){ r=(uint64_t)(((signed __int128)(int64_t)a*(int64_t)b)>>64); set_reg(rd,1,0,r); }
            else goto undef;
            cpu.pc=next; continue;
        }
        /* EXTR (extract / ROR-immediate alias) */
        if(((insn>>23)&0x3F)==0x27 && ((insn>>29)&3)==0){
            int sf=(insn>>31)&1;
            if(((insn>>22)&1)!=sf) goto undef;
            int rm=(insn>>16)&31, imms=(insn>>10)&63, rn=(insn>>5)&31, rd=insn&31;
            uint64_t a=get_reg(rn,sf,0), b=get_reg(rm,sf,0), r;
            if(sf){ r= imms? ((a<<(64-imms))|(b>>imms)) : b; }
            else { imms&=31; uint32_t aa=(uint32_t)a, bb=(uint32_t)b; r= imms? (uint32_t)((aa<<(32-imms))|(bb>>imms)) : bb; }
            set_reg(rd,sf,0,r); cpu.pc=next; continue;
        }
        /* Bitfield aliases for common shifts/extensions (UBFM/SBFM) */
        if(((insn>>22)&0x1FF)==0x1B0 || ((insn>>22)&0x1FF)==0x0B0 || ((insn>>24)&0x3F)==0x13 || ((insn>>24)&0x3F)==0x33){
            /* handled below cautiously by exact top patterns */
        }
        if((insn&0x7F800000)==0x13000000 || (insn&0x7F800000)==0x53000000 || (insn&0x7F800000)==0x93000000 || (insn&0x7F800000)==0xD3000000 || (insn&0x7F800000)==0x33000000 || (insn&0x7F800000)==0xB3000000){
            /* SBFM/BFM/UBFM generic bitfield (incl. SBFIZ/UBFIZ/BFI/BFXIL aliases) */
            int sf=(insn>>31)&1; int opc=(insn>>29)&3;
            int immr=(insn>>16)&0x3F, imms=(insn>>10)&0x3F, rn=(insn>>5)&31, rd=insn&31;
            int bits=sf?64:32;
            uint64_t dmask= bits==64?~0ULL:0xFFFFFFFFULL;
            uint64_t src=get_reg(rn,sf,0)&dmask;
            uint64_t dst=get_reg(rd,sf,0)&dmask;
            if(!sf){ immr&=31; imms&=31; }
            uint64_t r=0;
            if(opc==0){ /* SBFM */
                if(immr<=imms){ int w=imms-immr+1; uint64_t f=(src>>immr)&(w>=64?~0ULL:((1ULL<<w)-1)); r=(uint64_t)sext(f,w)&dmask; }
                else { int lsb=bits-immr, w=imms+1; uint64_t f=((src&(w>=64?~0ULL:((1ULL<<w)-1)))<<lsb)&dmask; r=f; if(((f>>(lsb+w-1))&1)&&lsb+w<bits) r|= (~0ULL<<(lsb+w))&dmask; }
            } else if(opc==2){ /* UBFM */
                if(immr<=imms){ int w=imms-immr+1; r=(src>>immr)&(w>=64?~0ULL:((1ULL<<w)-1)); }
                else { int lsb=bits-immr, w=imms+1; r=((src&(w>=64?~0ULL:((1ULL<<w)-1)))<<lsb)&dmask; }
            } else if(opc==1){ /* BFM */
                if(immr<=imms){ int w=imms-immr+1; uint64_t fm=((w>=64?~0ULL:((1ULL<<w)-1))<<immr)&dmask; r=(((dst&~fm)|(((src>>immr)<<immr)&fm))&dmask); }
                else { int lsb=bits-immr, w=imms+1; uint64_t fm=(((w>=64?~0ULL:((1ULL<<w)-1)))<<lsb)&dmask; r=(dst&~fm)|((src<<lsb)&fm); }
            } else goto undef;
            set_reg(rd,sf,0,r&dmask); cpu.pc=next; continue;
        }
        /* ---- ASIMD subset (vector) ---- */
        if(((insn>>24)&0x1F)==0x0E && ((insn>>21)&1)==1 && ((insn>>10)&1)){
            /* three-same */
            int Q=(insn>>30)&1, U=(insn>>29)&1, size=(insn>>22)&3;
            int rm=(insn>>16)&31, opc=(insn>>11)&31, rn=(insn>>5)&31, rd=insn&31;
            int total=Q?16:8, esz=1<<size, n=total/esz;
            if(opc>=24){
                /* FP three-same: op26 FADD/FSUB, op27 FMULX/FMUL, op31 FDIV(U), op30 FMAX/FMIN, op24 FMAXNM/FMINNM; b23 = sub/min flag, bit22 = type */
                int typebit=size&1, b23=(size>>1)&1, fop=-1;
                if(opc==26) fop=b23?1:0;
                else if(opc==27) fop=U?2:8;
                else if(opc==31&&U) fop=3;
                else if(opc==30&&!U) fop=b23?5:4;
                else if(opc==24&&!U) fop=b23?7:6;
                else goto undef;
                int fesz=typebit?8:4, fn=total/fesz;
                unsigned __int128 a=get_v128(rn), b=get_v128(rm), r=0;
                for(int i=0;i<fn;i++){
                    double av,bv,res;
                    if(fesz==4){ uint32_t x=(uint32_t)get_elem(a,i,4),y=(uint32_t)get_elem(b,i,4); float fa,fb; memcpy(&fa,&x,4); memcpy(&fb,&y,4); av=fa; bv=fb; }
                    else { uint64_t x=get_elem(a,i,8),y=get_elem(b,i,8); memcpy(&av,&x,8); memcpy(&bv,&y,8); }
                    switch(fop){
                        case 0: res=av+bv; break; case 1: res=av-bv; break;
                        case 2: case 8: res=av*bv; break; case 3: res=av/bv; break;
                        case 4: res=(isnan(av)||isnan(bv))?NAN:fmax(av,bv); break;
                        case 5: res=(isnan(av)||isnan(bv))?NAN:fmin(av,bv); break;
                        case 6: res=isnan(av)?bv:isnan(bv)?av:fmax(av,bv); break;
                        default: res=isnan(av)?bv:isnan(bv)?av:fmin(av,bv); break;
                    }
                    if(fesz==4){ float fr=(float)res; uint32_t xb; memcpy(&xb,&fr,4); r=set_elem(r,i,4,xb); }
                    else { uint64_t xb; memcpy(&xb,&res,8); r=set_elem(r,i,8,xb); }
                }
                set_v128(rd,r); cpu.pc=next; continue;
            }
            if(opc==3){
                unsigned __int128 a=get_v128(rn), b=get_v128(rm), old=get_v128(rd), r=0;
                unsigned __int128 mask = Q?~(unsigned __int128)0:0xFFFFFFFFFFFFFFFFULL;
                a&=mask;b&=mask;old&=mask;
                if(!U && size==0) r=a&b; else if(!U && size==1) r=a&~b; else if(!U && size==2) r=a|b;
                else if(!U && size==3) r=a|~b;
                else if(U && size==0) r=a^b;
                else if(U && size==1) r=(a&b)|(~a&old); /* BSL */
                else if(U && size==2) r=(a&~b)|(old&b); /* BIT */
                else r=(a&b)|(~a&old); /* BIF approx by BSL form */
                if(U&&size==3) r=(old&~a)|(b&a);
                set_v128(rd,r&mask); cpu.pc=next; continue;
            }
            if(opc==16||opc==17||opc==6||opc==7||opc==12||opc==13||opc==18||opc==19||opc==8||opc==9||opc==10){
                unsigned __int128 a=get_v128(rn), b=get_v128(rm), old=get_v128(rd), r=old;
                int bits=esz*8;
                for(int i=0;i<n;i++){
                    uint64_t av=get_elem(a,i,esz), bv=get_elem(b,i,esz), ov=get_elem(old,i,esz), res=0;
                    uint64_t em=(bits>=64)?~0ULL:((1ULL<<bits)-1);
                    if(opc==16) res= U? (av-bv):(av+bv);
                    else if(opc==17) res= (av==bv)?em:0;
                    else if(opc==6) res= U? (av>bv?em:0):(((int64_t)sext(av,bits))>((int64_t)sext(bv,bits))?em:0);
                    else if(opc==7) res= U? (av>=bv?em:0):(((int64_t)sext(av,bits))>=((int64_t)sext(bv,bits))?em:0);
                    else if(opc==12) res= U? (av>bv?av:bv):(((int64_t)sext(av,bits))>((int64_t)sext(bv,bits))?av:bv);
                    else if(opc==13) res= U? (av<bv?av:bv):(((int64_t)sext(av,bits))<((int64_t)sext(bv,bits))?av:bv);
                    else if(opc==8||opc==9||opc==10){
                        int64_t amt=(int64_t)sext(bv,bits);
                        if(opc==9){
                            /* SQSHL/UQSHL saturating */
                            __int128 sv = U? (__int128)av : (__int128)sext(av,bits);
                            __int128 rv;
                            if(amt>=0){ rv = sv<<amt; }
                            else { int s=(int)(-amt); if(s>=127) rv = sv<0?-1:0; else { __int128 rr = sv + ((__int128)1<<(s-1)); rv = U? (__int128)((unsigned __int128)rr>>s) : (rr>>s); } }
                            if(U){ unsigned __int128 mx = bits>=64? ~(unsigned __int128)0 : (((unsigned __int128)1<<bits)-1); res = rv<0?0:(uint64_t)(rv>(__int128)mx?mx:rv); }
                            else { __int128 mx = (__int128)(((unsigned __int128)1<<(bits-1))-1); __int128 mn = -mx-1; if(bits>=64){ mx=INT64_MAX; mn=INT64_MIN; } res=(uint64_t)(rv>mx?mx:rv<mn?mn:rv); }
                        } else if(opc==10){
                            /* SRSHL/URSHL rounding */
                            if(amt>=0){ int s=(int)amt; if(s==0) res=av; else if(U){ res=(av+((s>=64)?0:(1ULL<<(s-1<63?s-1:63))))>>(s>=64?63:s); if(s>=64)res=0; } else { __int128 sv=(__int128)sext(av,bits); sv += (s<127? (__int128)(((unsigned __int128)1<<(s-1))) : 0); res=(uint64_t)(s>=127?(sv<0?-1:0):(sv>>s)); } }
                            else { int s=(int)(-amt); res= U? (av<< (s>=bits?0:s)) : (uint64_t)(((int64_t)sext(av,bits))<< (s>=bits?0:s)); if(s>=bits) res=0; if(!U&&s>=bits) res=(uint64_t)sext(av,bits)<0?~0ULL:0; }
                        } else {
                            /* SSHL/USHL plain */
                            if(amt>=0){ int s=(int)amt; res= U? (s>=bits?0:av<<s) : (uint64_t)(((int64_t)sext(av,bits))<<(s>=bits?0:s)); if(s>=bits&&!U) res=0; }
                            else { int s=(int)(-amt); if(s>=bits) res= U?0:(((int64_t)sext(av,bits))<0?~0ULL:0); else res= U? (av>>s) : (uint64_t)(((int64_t)sext(av,bits))>>s); }
                        }
                    }
                    else if(opc==19) res=av*bv;
                    else if(opc==18){ uint64_t prod=0; if(bits<=32) prod=(uint64_t)((uint32_t)av*(uint32_t)bv); else prod=av*bv; res= U?(ov-prod):(ov+prod); }
                    r=set_elem(r,i,esz,res);
                }
                /* zero above total when Q=0 */
                if(!Q) r&=0xFFFFFFFFFFFFFFFFULL;
                set_v128(rd,r); cpu.pc=next; continue;
            }
            goto undef;
        }
        if(((insn>>24)&0x1F)==0x0E && ((insn>>21)&1)==1 && ((insn>>10)&3)==0){
            /* ASIMD three-different (long) ops: dest always 128-bit, source esize = 1<<size */
            int Q=(insn>>30)&1, U=(insn>>29)&1, size=(insn>>22)&3;
            int rm=(insn>>16)&31, opc4=(insn>>12)&15, rn=(insn>>5)&31, rd=insn&31;
            int sesz=1<<size; if(sesz>=8) goto undef;
            if(!(opc4==0||opc4==2||opc4==5||opc4==8||opc4==10||opc4==12)) goto undef;
            int desz=sesz*2, dn=16/desz, off=Q?dn:0;
            unsigned __int128 a=get_v128(rn), b=get_v128(rm), old=get_v128(rd), r=old;
            for(int i=0;i<dn;i++){
                uint64_t av=get_elem(a,off+i,sesz), bv=get_elem(b,off+i,sesz), ov=get_elem(old,i,desz);
                __int128 sa = U? (__int128)av : (__int128)sext(av,sesz*8);
                __int128 sb = U? (__int128)bv : (__int128)sext(bv,sesz*8);
                __int128 rr=0;
                if(opc4==0) rr=sa+sb;
                else if(opc4==2) rr=sa-sb;
                else if(opc4==12) rr=sa*sb;
                else if(opc4==5){ __int128 d=sa-sb; if(d<0)d=-d; rr=(__int128)ov+d; }
                else if(opc4==8) rr=(__int128)ov+sa*sb;
                else rr=(__int128)ov-sa*sb;
                r=set_elem(r,i,desz,(uint64_t)rr);
            }
            set_v128(rd,r); cpu.pc=next; continue;
        }
        if(((insn>>24)&0x1F)==0x0E && ((insn>>21)&1)==1 && ((insn>>10)&3)==2){
            int Q=(insn>>30)&1, U=(insn>>29)&1, size=(insn>>22)&3;
            int f1716=(insn>>16)&31, rn=(insn>>5)&31, rd=insn&31;
            { /* FP one-source: FABS/FNEG/FSQRT (bits15-11==31), FRINTN (==17) */
                int opc11=(insn>>11)&31;
                if(opc11==31 && (f1716==0||f1716==1)){
                    int isd=size&1, fesz=isd?8:4, fn=(Q?16:8)/fesz;
                    unsigned __int128 a=get_v128(rn), r=0;
                    for(int i=0;i<fn;i++){
                        double av,res;
                        if(fesz==4){ uint32_t x=(uint32_t)get_elem(a,i,4); float fa; memcpy(&fa,&x,4); av=fa; }
                        else { uint64_t x=get_elem(a,i,8); memcpy(&av,&x,8); }
                        res = f1716==1? sqrt(av) : (U? -av : fabs(av));
                        if(fesz==4){ float fr=(float)res; uint32_t xb; memcpy(&xb,&fr,4); r=set_elem(r,i,4,xb); }
                        else { uint64_t xb; memcpy(&xb,&res,8); r=set_elem(r,i,8,xb); }
                    }
                    set_v128(rd,r); cpu.pc=next; continue;
                }
                if(f1716==1 && (opc11==27||opc11==21||opc11==23||opc11==25||opc11==17||opc11==19)){
                    int isd=size&1, b23=(size>>1)&1, fesz=isd?8:4, fn=(Q?16:8)/fesz;
                    unsigned __int128 a=get_v128(rn), r=0;
                    for(int i=0;i<fn;i++){
                        if(opc11==27){ /* SCVTF/UCVTF vector */
                            uint64_t iv=get_elem(a,i,fesz);
                            double v= U? ldexp((double)iv,0) : ldexp((double)(int64_t)sext(iv,fesz*8),0);
                            if(fesz==4){ float fr=(float)v; uint32_t xb; memcpy(&xb,&fr,4); r=set_elem(r,i,4,xb); }
                            else { uint64_t xb; memcpy(&xb,&v,8); r=set_elem(r,i,8,xb); }
                        } else {
                            double av;
                            if(fesz==4){ uint32_t x=(uint32_t)get_elem(a,i,4); float fa; memcpy(&fa,&x,4); av=fa; }
                            else { uint64_t x=get_elem(a,i,8); memcpy(&av,&x,8); }
                            if(opc11==17||opc11==19){ /* FRINT */
                                double res;
                                if(opc11==17) res= U? (b23? nearbyint(av) : round(av)) : (b23? ceil(av) : nearbyint(av));
                                else res= U? nearbyint(av) : (b23? trunc(av) : floor(av));
                                if(fesz==4){ float fr=(float)res; uint32_t xb; memcpy(&xb,&fr,4); r=set_elem(r,i,4,xb); }
                                else { uint64_t xb; memcpy(&xb,&res,8); r=set_elem(r,i,8,xb); }
                            } else { /* FCVT to int vector */
                                int rmode = opc11==21? (b23?1:0) : opc11==23? (b23?3:2) : 4;
                                uint64_t res=fp_to_int(av,fesz==8,U,rmode);
                                r=set_elem(r,i,fesz,res);
                            }
                        }
                    }
                    set_v128(rd,r); cpu.pc=next; continue;
                }
                if(opc11==17 && f1716==1 && !U){
                    int isd=size&1, fesz=isd?8:4, fn=(Q?16:8)/fesz;
                    unsigned __int128 a=get_v128(rn), r=0;
                    for(int i=0;i<fn;i++){
                        double av,res;
                        if(fesz==4){ uint32_t x=(uint32_t)get_elem(a,i,4); float fa; memcpy(&fa,&x,4); av=fa; }
                        else { uint64_t x=get_elem(a,i,8); memcpy(&av,&x,8); }
                        res=nearbyint(av);
                        if(fesz==4){ float fr=(float)res; uint32_t xb; memcpy(&xb,&fr,4); r=set_elem(r,i,4,xb); }
                        else { uint64_t xb; memcpy(&xb,&res,8); r=set_elem(r,i,8,xb); }
                    }
                    set_v128(rd,r); cpu.pc=next; continue;
                }
            }
            int total=Q?16:8, esz=1<<size, n=total/esz;
            if(f1716==0){
                /* one-source: bits15-12 opcode */
                int opc4=(insn>>12)&15; unsigned __int128 a=get_v128(rn), r=0;
                if(opc4==5 && U){ r=~a; if(!Q)r&=0xFFFFFFFFFFFFFFFFULL; set_v128(rd,r); cpu.pc=next; continue; } /* MVN */
                if(opc4==9){ /* CMEQ (U0) / CMLE (U1) with zero */ unsigned __int128 rr=0; uint64_t em=esz>=8?~0ULL:((1ULL<<(esz*8))-1); for(int i=0;i<n;i++){ int64_t sv=(int64_t)sext(get_elem(a,i,esz),esz*8); if(U? (sv<=0):(get_elem(a,i,esz)==0)) rr=set_elem(rr,i,esz,em); } set_v128(rd,rr); cpu.pc=next; continue; }
                if(opc4==8){ /* CMGT (U0) / CMGE (U1) with zero */ unsigned __int128 rr=0; uint64_t em=esz>=8?~0ULL:((1ULL<<(esz*8))-1); for(int i=0;i<n;i++){ int64_t sv=(int64_t)sext(get_elem(a,i,esz),esz*8); if(U? (sv>=0):(sv>0)) rr=set_elem(rr,i,esz,em); } set_v128(rd,rr); cpu.pc=next; continue; }
                if(opc4==4){ /* CLS (U0) / CLZ (U1) per element */ unsigned __int128 rr=0; int bits=esz*8; for(int i=0;i<n;i++){ uint64_t av=get_elem(a,i,esz); int cnt=0; if(U){ uint64_t v=av; while(v && cnt<bits){cnt++; v<<=1;} if(av==0)cnt=bits; } else { int sign=(av>>(bits-1))&1; for(int b=bits-2;b>=0;b--){ if(((av>>b)&1)!=sign)break; cnt++; } } rr=set_elem(rr,i,esz,cnt); } set_v128(rd,rr); cpu.pc=next; continue; }
                if(opc4==5 && !U){ /* CNT */ unsigned __int128 rr=0; for(int i=0;i<n;i++){ uint64_t av=get_elem(a,i,esz); int c=0; for(int b=0;b<esz*8;b++) if(av>>b&1)c++; rr=set_elem(rr,i,esz,c); } set_v128(rd,rr); cpu.pc=next; continue; }
                if(opc4==0||opc4==1){ /* REV: group bytes 8/4 (opc0 by size) or 2 (opc1) */ int grp = (opc4==1)?2:(size==0?8:4); unsigned char buf[16]; memcpy(buf,&a,16); unsigned char out[16]={0}; for(int g=0;g<total/grp;g++) for(int i=0;i<grp;i++) out[g*grp+i]=buf[g*grp+(grp-1-i)]; memcpy(&r,out,16); if(!Q) r&=0xFFFFFFFFFFFFFFFFULL; set_v128(rd,r); cpu.pc=next; continue; }
                goto undef;
            }
            if(((insn>>17)&0xF)==8){
                /* across lanes: opcode5 bits16-12 */
                int opc5=(insn>>12)&31; unsigned __int128 a=get_v128(rn);
                uint64_t acc=0; int first=1;
                for(int i=0;i<n;i++){ uint64_t av=get_elem(a,i,esz);
                    if(opc5==27){ acc+=av; } /* ADDV */
                    else if(first){ acc=av; first=0; }
                    else if(opc5==10){ acc= U? (av>acc?av:acc):(((int64_t)sext(av,esz*8))>((int64_t)sext(acc,esz*8))?av:acc); }
                    else if(opc5==26){ acc= U? (av<acc?av:acc):(((int64_t)sext(av,esz*8))<((int64_t)sext(acc,esz*8))?av:acc); }
                    else goto undef;
                }
                unsigned __int128 r=set_elem(0,0,esz,acc); set_v128(rd,r); cpu.pc=next; continue;
            }
            goto undef;
        }
        if((insn&0xBFE08000)==0x2E000000){
            /* EXT: extract from concatenated Rn:Rm */
            int Q=(insn>>30)&1, rm=(insn>>16)&31, imm=(insn>>11)&15, rn=(insn>>5)&31, rd=insn&31;
            int total=Q?16:8;
            unsigned char buf[32]; unsigned __int128 a=get_v128(rn), b=get_v128(rm);
            memcpy(buf,&a,16); memcpy(buf+16,&b,16);
            unsigned char out[16]={0}; for(int i=0;i<total;i++) out[i]=buf[imm+i];
            unsigned __int128 r=0; memcpy(&r,out,16); set_v128(rd,r); cpu.pc=next; continue;
        }
        if(((insn>>24)&0x1F)==0x0E && ((insn>>21)&1)==0 && ((insn>>10)&3)==2 && ((insn>>15)&1)==0){
            /* ZIP/UZP/TRN permute: opcode bits14-12 */
            int Q=(insn>>30)&1, size=(insn>>22)&3, rm=(insn>>16)&31, opc3=(insn>>12)&7, rn=(insn>>5)&31, rd=insn&31;
            int total=Q?16:8, esz=1<<size, n=total/esz; if(n<2) goto undef;
            unsigned __int128 a=get_v128(rn), b=get_v128(rm), r=0;
            uint64_t av[16],bv[16]; for(int i=0;i<n;i++){av[i]=get_elem(a,i,esz); bv[i]=get_elem(b,i,esz);}
            if(opc3==1||opc3==5){ /* UZP1/UZP2 even/odd of concat */
                uint64_t c[32]; for(int i=0;i<n;i++){c[i]=av[i];c[n+i]=bv[i];}
                int base=(opc3==5)?1:0; for(int i=0;i<n;i++) r=set_elem(r,i,esz,c[base+2*i]);
            } else if(opc3==3||opc3==7){ /* ZIP1/ZIP2 */
                int off=(opc3==7)?n/2:0; for(int i=0;i<n/2;i++){ r=set_elem(r,2*i,esz,av[off+i]); r=set_elem(r,2*i+1,esz,bv[off+i]); }
            } else if(opc3==2||opc3==6){ /* TRN1/TRN2 even/odd interleave */
                int base=(opc3==6)?1:0; for(int i=0;i<n/2;i++){ r=set_elem(r,2*i,esz,av[base+2*i]); r=set_elem(r,2*i+1,esz,bv[base+2*i]); }
            } else goto undef;
            set_v128(rd,r); cpu.pc=next; continue;
        }
        if(((insn>>24)&0x1F)==0x1E && ((insn>>21)&1)==0 && ((insn>>10)&63)==1){
            /* scalar INS: mov s/d, v[ lane ] */
            int imm5=(insn>>16)&31, rn=(insn>>5)&31, rd=insn&31;
            int p=0; while(p<5 && !((imm5>>p)&1)) p++;
            if(p>3) goto undef;
            int esz=1<<p, idx=imm5>>(p+1);
            uint64_t val=get_elem(get_v128(rn),idx,esz);
            set_v128(rd,set_elem(0,0,esz,val)); cpu.pc=next; continue;
        }
        if(((insn>>24)&0x1F)==0x0E && ((insn>>21)&1)==0 && ((insn>>10)&1)){
            /* copy: DUP GP / INS GP / SMOV / UMOV */
            int Q=(insn>>30)&1, imm5=(insn>>16)&31, sub=(insn>>12)&15, rn=(insn>>5)&31, rd=insn&31;
            int p=0; while(p<5 && !((imm5>>p)&1)) p++;
            if(p>=4) goto undef;
            int esz=1<<p, idx=imm5>>(p+1);
            int total=Q?16:8;
            if(sub==0){ /* DUP GP -> all lanes */
                uint64_t src = (esz==8)? cpu.x[rn] : (uint32_t)cpu.x[rn];
                unsigned __int128 r=0; for(int i=0;i<total/esz;i++) r=set_elem(r,i,esz,src); set_v128(rd,r); cpu.pc=next; continue;
            }
            if(sub==1){ /* INS GP -> element */
                uint64_t src = (esz==8)? cpu.x[rn] : (uint32_t)cpu.x[rn];
                unsigned __int128 r=set_elem(get_v128(rd),idx,esz,src); set_v128(rd,r); cpu.pc=next; continue;
            }
            if(sub==2 || sub==3){ /* SMOV / UMOV element -> GP */
                uint64_t av=get_elem(get_v128(rn),idx,esz); uint64_t res=av;
                if(sub==2) res=(uint64_t)sext(av,esz*8);
                set_reg(rd, esz==8?1:0, 0, res); cpu.pc=next; continue;
            }
            goto undef;
        }
        if(((insn>>24)&0x1F)==0x0F && ((insn>>19)&0x1F)!=0 && ((insn>>10)&1)){
            /* ASIMD shift by immediate */
            int Q=(insn>>30)&1, U=(insn>>29)&1, immh=(insn>>19)&15, immb=(insn>>16)&7, opc=(insn>>11)&31;
            int rn=(insn>>5)&31, rd=insn&31;
            int V=(immh<<3)|immb;
            int ebits= immh&8?64:immh&4?32:immh&2?16:immh&1?8:0;
            if(!ebits) goto undef;
            int esz=ebits/8, total=Q?16:8, n=total/esz;
            unsigned __int128 a=get_v128(rn), r=0;
            if(opc==10){ /* SHL */
                int s=V-ebits; if(s<0||s>=ebits) goto undef;
                for(int i=0;i<n;i++) r=set_elem(r,i,esz,get_elem(a,i,esz)<<s);
            } else if(opc==0||opc==4){ /* SSHR/USHR, SRSHR/URSHR */
                int s=2*ebits-V; if(s<1||s>ebits) goto undef;
                for(int i=0;i<n;i++){
                    uint64_t av=get_elem(a,i,esz); uint64_t res=0;
                    if(U){
                        unsigned __int128 v=av; if(opc==4&&s>=1&&s<=64) v+=(unsigned __int128)1<<(s-1);
                        res= s>=64?0:(uint64_t)(v>>s);
                    } else {
                        __int128 sv=(__int128)sext(av,ebits); if(opc==4&&s>=1) sv+=((__int128)1<<(s-1));
                        res=(uint64_t)(s>=127?(sv<0?-1:0):(sv>>s));
                    }
                    r=set_elem(r,i,esz,res);
                }
            } else if(opc==14||opc==12){ /* SQSHL/UQSHL (14), SQSHLU (12,U) saturating left */
                int s=V-ebits; if(s<0||s>=ebits) goto undef;
                for(int i=0;i<n;i++){
                    uint64_t av=get_elem(a,i,esz); uint64_t res=0;
                    if(opc==12){
                        __int128 sv=(__int128)sext(av,ebits)<<s;
                        unsigned __int128 mx= ebits>=64?~(unsigned __int128)0:(((unsigned __int128)1<<ebits)-1);
                        res=(uint64_t)(sv<0?0:sv>(__int128)mx?(uint64_t)mx:(uint64_t)sv);
                    } else if(U){
                        unsigned __int128 v=(unsigned __int128)av<<s;
                        unsigned __int128 mx= ebits>=64?~(unsigned __int128)0:(((unsigned __int128)1<<ebits)-1);
                        res=(uint64_t)(v>mx?mx:v);
                    } else {
                        __int128 sv=(__int128)sext(av,ebits)<<s;
                        __int128 mx= ebits>=64?INT64_MAX:((__int128)1<<(ebits-1))-1;
                        __int128 mn= ebits>=64?INT64_MIN:-mx-1;
                        res=(uint64_t)(sv>mx?mx:sv<mn?mn:sv);
                    }
                    r=set_elem(r,i,esz,res);
                }
            } else if(opc==28){ /* SCVTF/UCVTF fixed-point */
                int fbits=2*ebits-V;
                if(ebits!=32&&ebits!=64) goto undef;
                for(int i=0;i<n;i++){
                    uint64_t av=get_elem(a,i,esz);
                    double v= U? ldexp((double)av,-fbits) : ldexp((double)(int64_t)sext(av,ebits),-fbits);
                    if(ebits==32){ float fr=(float)v; uint32_t xb; memcpy(&xb,&fr,4); r=set_elem(r,i,4,xb); }
                    else { uint64_t xb; memcpy(&xb,&v,8); r=set_elem(r,i,8,xb); }
                }
            } else if(opc==31){ /* FCVTZS/FCVTZU fixed-point */
                int fbits=2*ebits-V;
                if(ebits!=32&&ebits!=64) goto undef;
                for(int i=0;i<n;i++){
                    double fv;
                    if(ebits==32){ uint32_t x=(uint32_t)get_elem(a,i,4); float fa; memcpy(&fa,&x,4); fv=fa; }
                    else { uint64_t x=get_elem(a,i,8); memcpy(&fv,&x,8); }
                    double v=ldexp(fv,fbits);
                    uint64_t res=fp_to_int(v,ebits==64,U,3);
                    r=set_elem(r,i,esz,res);
                }
            } else goto undef;
            set_v128(rd,r); cpu.pc=next; continue;
        }
        if(((insn>>24)&0x1F)==0x0F && ((insn>>19)&0x1F)==0 && ((insn>>10)&1)){
            /* ASIMD modified immediate MOVI/MVNI */
            int Q=(insn>>30)&1, op=(insn>>29)&1, cmode=(insn>>12)&15, rd=insn&31;
            uint32_t imm8=(((insn>>16)&7)<<5)|((insn>>5)&31);
            unsigned __int128 r=0; int total=Q?16:8;
            if(cmode==14 && !op){ for(int i=0;i<total;i++) r|= (unsigned __int128)(imm8&0xFF)<<(i*8); set_v128(rd,r); cpu.pc=next; continue; }
            if(cmode==14 && op){ /* MOVI .1d/.2d: imm8 zero-extended per 64-bit lane */
                r|= (unsigned __int128)(uint8_t)imm8; if(Q) r|= (unsigned __int128)(uint8_t)imm8<<64; set_v128(rd,r); cpu.pc=next; continue; }
            if(cmode==15 && op){ for(int i=0;i<total;i++) r|= (unsigned __int128)(uint8_t)~imm8<<(i*8); set_v128(rd,r); cpu.pc=next; continue; }
            { int lane=0, sh=0;
              if(cmode==0){lane=4;sh=0;} else if(cmode==2){lane=4;sh=8;} else if(cmode==4){lane=4;sh=16;} else if(cmode==6){lane=4;sh=24;}
              else if(cmode==8){lane=2;sh=0;} else if(cmode==10){lane=2;sh=8;}
              else goto undef;
              uint64_t lv=((uint64_t)(uint8_t)imm8)<<sh;
              uint64_t lmask= lane>=8?~0ULL:((1ULL<<(lane*8))-1);
              if(op) lv=~lv&lmask;
              for(int i=0;i<total/lane;i++) r=set_elem(r,i,lane,lv);
              set_v128(rd,r); cpu.pc=next; continue; }
        }
        /* FMOV (scalar) GPR <-> SIMD */
        if((insn&0x7F000000)==0x1E000000 && ((insn>>21)&1)){
            int type=(insn>>22)&3, dir=(insn>>16)&31, rn=(insn>>5)&31, rd=insn&31;
            if(((insn>>10)&63)==0 && (dir==6||dir==7) && (type==0||type==1)){
                int sf=(insn>>31)&1;
                if(dir==6){ /* to GP */ uint64_t v= type==0? (uint32_t)get_v128(rn) : (uint64_t)get_v128(rn); set_reg(rd,sf,0,v); }
                else { unsigned __int128 v= type==0? (unsigned __int128)(uint32_t)cpu.x[rn] : (unsigned __int128)cpu.x[rn]; set_v128(rd,v); }
                cpu.pc=next; continue;
            }
        }
        /* SIMD load/store pair */
        if((insn&0x3A000000)==0x28000000 && ((insn>>26)&1)){
            int opc=(insn>>30)&3, mode=(insn>>23)&3, L=(insn>>22)&1;
            int64_t imm7=sext((insn>>15)&0x7F,7);
            int rt2=(insn>>10)&31, rn=(insn>>5)&31, rt=insn&31;
            int bytes = opc==0?4:opc==1?8:opc==2?16:0; if(!bytes) goto undef;
            int64_t off=imm7*bytes; uint64_t base=get_reg(rn,1,1);
            uint64_t addr=(mode==1)?base:base+off;
            if(L){
                unsigned char b1[16]={0},b2[16]={0}; unsigned __int128 v1=0,v2=0;
                memcpy(b1,(void*)(uintptr_t)addr,bytes); memcpy(b2,(void*)(uintptr_t)(addr+bytes),bytes);
                memcpy(&v1,b1,16); memcpy(&v2,b2,16); set_v128(rt,v1); set_v128(rt2,v2);
            } else {
                unsigned __int128 v1=get_v128(rt),v2=get_v128(rt2); unsigned char b1[16],b2[16]; memcpy(b1,&v1,16); memcpy(b2,&v2,16);
                memcpy((void*)(uintptr_t)addr,b1,bytes); memcpy((void*)(uintptr_t)(addr+bytes),b2,bytes);
            }
            if(mode==1||mode==3) set_reg(rn,1,1,base+off);
            cpu.pc=next; continue;
        }
        /* Load/store pair (signed offset / pre / post), GP regs only */
        if((insn&0x3A000000)==0x28000000 && ((insn>>26)&1)==0){
            int opc=(insn>>30)&3, mode=(insn>>23)&3, L=(insn>>22)&1;
            int64_t imm7=sext((insn>>15)&0x7F,7);
            int rt2=(insn>>10)&31, rn=(insn>>5)&31, rt=insn&31;
            int sz = (opc==2)?8:4;
            int64_t off=imm7*sz;
            uint64_t base=get_reg(rn,1,1), addr=base;
            if(mode==1) addr=base; else addr=base+off; /* post: addr=base; pre/signed: base+off */
            if(mode==3) addr=base+off;
            if(L){
                uint64_t v1=rd_mem(addr,sz), v2=rd_mem(addr+sz,sz);
                if(opc==1){ v1=(uint64_t)(int64_t)(int32_t)v1; v2=(uint64_t)(int64_t)(int32_t)v2; }
                set_reg(rt,opc==2,0,v1); set_reg(rt2,opc==2,0,v2);
            } else {
                wr_mem(addr,get_reg(rt,opc==2,0),sz); wr_mem(addr+sz,get_reg(rt2,opc==2,0),sz);
            }
            if(mode==1) set_reg(rn,1,1,base+off);
            if(mode==3) set_reg(rn,1,1,base+off);
            cpu.pc=next; continue;
        }
        /* Load literal */
        if((insn&0x3B000000)==0x18000000){
            int opc=(insn>>30)&3, rt=insn&31;
            int64_t imm=sext((insn>>5)&0x7FFFF,19)<<2;
            uint64_t addr=pc+imm;
            if(opc==0) set_reg(rt,0,0,rd_mem(addr,4));
            else if(opc==1) set_reg(rt,1,0,rd_mem(addr,8));
            else if(opc==2) set_reg(rt,1,0,(uint64_t)(int64_t)(int32_t)rd_mem(addr,4));
            else goto undef;
            cpu.pc=next; continue;
        }
        /* SIMD load/store unsigned imm / unscaled / pre-post */
        if(((insn>>24)&0x3F)==0x3D || ((insn>>24)&0x3F)==0x3C){
            int size=(insn>>30)&3, opc=(insn>>22)&3;
            int is_unsigned=((insn>>24)&0x3F)==0x3D;
            int rn=(insn>>5)&31, rt=insn&31;
            uint64_t base=get_reg(rn,1,1); uint64_t addr; int64_t off=0; int mode=(insn>>10)&3;
            if(((insn>>21)&1)) goto undef; /* register-offset SIMD deferred */
            if(is_unsigned){ uint32_t imm12=(insn>>10)&0xFFF; int bytes=(size==0&&(opc>>1)==1)?16:(1<<size); addr=base+(((uint64_t)imm12)<<(bytes==16?4:size)); }
            else { off=sext((insn>>12)&0x1FF,9); addr= (mode==1)? base : base+off; }
            int bytes=(size==0&&(opc>>1)==1)?16:(1<<size);
            int is_load=(opc&1)!=0;
            if(is_load){
                unsigned __int128 v=0; unsigned char buf[16]={0};
                if(sigsetjmp(g_fault_jb,1)){ fprintf(stderr,"tl-run: guest memory fault reading %#llx at pc=%#llx\n",(unsigned long long)g_fault_addr,(unsigned long long)g_cur_pc); exit(139); }
                g_fault_armed=1; memcpy(buf,(void*)(uintptr_t)addr,bytes); g_fault_armed=0; memcpy(&v,buf,16); set_v128(rt,v);
            } else {
                unsigned __int128 v=get_v128(rt); unsigned char buf[16]; memcpy(buf,&v,16);
                if(sigsetjmp(g_fault_jb,1)){ fprintf(stderr,"tl-run: guest memory fault writing %#llx at pc=%#llx\n",(unsigned long long)g_fault_addr,(unsigned long long)g_cur_pc); exit(139); }
                g_fault_armed=1; memcpy((void*)(uintptr_t)addr,buf,bytes); g_fault_armed=0;
            }
            if(!is_unsigned){ if(mode==1||mode==3) set_reg(rn,1,1,base+off); }
            cpu.pc=next; continue;
        }
        /* ASIMD scalar three-same FP: FABD (opcode bits15-12 == 13) */
        if(((insn>>24)&0x1F)==0x1E && ((insn>>21)&1) && ((insn>>10)&3)==1){
            int size=(insn>>22)&3, rm=(insn>>16)&31, opc=(insn>>12)&15, rn=(insn>>5)&31, rd=insn&31;
            if(opc==13 && size==2){ sv_s(rd,fabsf(gv_s(rn)-gv_s(rm))); cpu.pc=next; continue; }
            if(opc==13 && size==3){ sv_d(rd,fabs(gv_d(rn)-gv_d(rm))); cpu.pc=next; continue; }
            goto undef;
        }
        /* ---- atomics: exclusive / acquire-release / CAS / AMO ---- */
        if(((insn>>24)&0x3F)==0x08){
            int asize=(insn>>30)&3; int o2=(insn>>23)&1, L=(insn>>22)&1, o1=(insn>>21)&1;
            int rs=(insn>>16)&31, o0=(insn>>15)&1, rt2=(insn>>10)&31;
            int rn=(insn>>5)&31, rt=insn&31;
            uint64_t addr=get_reg(rn,1,1);
            int sz=1<<asize;
            static _Thread_local uint64_t tls_res_addr=0, tls_res_gen=0;
            static pthread_mutex_t atomic_lock = PTHREAD_MUTEX_INITIALIZER;
            if(o2==1 && o1==1){
                /* CAS single: compare Rs, store Rt, Rs = old */
                uint64_t expv=get_reg(rs,1,0), cur=0; int ok=0;
                if(sz==1){ uint8_t e=(uint8_t)expv; ok=__atomic_compare_exchange_n((uint8_t*)(uintptr_t)addr,&e,(uint8_t)get_reg(rt,1,0),0,__ATOMIC_SEQ_CST,__ATOMIC_SEQ_CST); cur=e; }
                else if(sz==2){ uint16_t e=(uint16_t)expv; ok=__atomic_compare_exchange_n((uint16_t*)(uintptr_t)addr,&e,(uint16_t)get_reg(rt,1,0),0,__ATOMIC_SEQ_CST,__ATOMIC_SEQ_CST); cur=e; }
                else if(sz==4){ uint32_t e=(uint32_t)expv; ok=__atomic_compare_exchange_n((uint32_t*)(uintptr_t)addr,&e,(uint32_t)get_reg(rt,1,0),0,__ATOMIC_SEQ_CST,__ATOMIC_SEQ_CST); cur=e; }
                else { uint64_t e=expv; ok=__atomic_compare_exchange_n((uint64_t*)(uintptr_t)addr,&e,get_reg(rt,1,0),0,__ATOMIC_SEQ_CST,__ATOMIC_SEQ_CST); cur=e; }
                (void)ok;
                set_reg(rs,1,0,cur);
                cpu.pc=next; continue;
            }
            if(o2==0 && o1==1){
                if(rs==31) goto undef; /* LDXP/STXP pair exclusives: not yet */
                /* CASP pair (pair size = bit30) */
                int pair64=(insn>>30)&1;
                pthread_mutex_lock(&atomic_lock);
                if(pair64){
                    unsigned __int128 expv=((unsigned __int128)get_reg((rs+1)&31,1,0)<<64)|get_reg(rs,1,0);
                    unsigned __int128 curv; memcpy(&curv,(void*)(uintptr_t)addr,16);
                    if(curv==expv){ unsigned __int128 des=((unsigned __int128)get_reg((rt+1)&31,1,0)<<64)|get_reg(rt,1,0); memcpy((void*)(uintptr_t)addr,&des,16); }
                    set_reg(rs,1,0,(uint64_t)curv); set_reg((rs+1)&31,1,0,(uint64_t)(curv>>64));
                } else {
                    uint64_t expv=((uint64_t)(uint32_t)get_reg((rs+1)&31,1,0)<<32)|(uint32_t)get_reg(rs,1,0);
                    uint64_t curv; memcpy(&curv,(void*)(uintptr_t)addr,8);
                    if(curv==expv){ uint64_t des=((uint64_t)(uint32_t)get_reg((rt+1)&31,1,0)<<32)|(uint32_t)get_reg(rt,1,0); memcpy((void*)(uintptr_t)addr,&des,8); }
                    set_reg(rs,1,0,(uint32_t)curv); set_reg((rs+1)&31,1,0,(uint32_t)(curv>>32));
                }
                pthread_mutex_unlock(&atomic_lock);
                cpu.pc=next; continue;
            }
            if(o2==0 && o1==0){
                if(rt2!=31) goto undef; /* pair exclusives without o1: reserved/undef */
                /* LDXR/LDAXR (L=1) or STXR/STLXR (L=0) */
                if(L){
                    uint64_t v=rd_mem(addr,sz);
                    tls_res_addr=addr; tls_res_gen=__atomic_load_n(&g_store_gen,__ATOMIC_RELAXED);
                    set_reg(rt,asize==3,0,v);
                } else {
                    pthread_mutex_lock(&atomic_lock);
                    int ok = (tls_res_addr==addr && tls_res_gen==g_store_gen);
                    if(ok){ uint64_t v=get_reg(rt,1,0); if(sigsetjmp(g_fault_jb,1)){ pthread_mutex_unlock(&atomic_lock); fprintf(stderr,"tl-run: guest memory fault writing %#llx at pc=%#llx\n",(unsigned long long)g_fault_addr,(unsigned long long)g_cur_pc); exit(139); } g_fault_armed=1; memcpy((void*)(uintptr_t)addr,&v,sz); g_fault_armed=0; }
                    tls_res_addr=0;
                    pthread_mutex_unlock(&atomic_lock);
                    set_reg(rs,0,0,ok?0:1);
                }
                cpu.pc=next; continue;
            }
            if(o2==1 && o1==0){
                /* LDAR (L=1) / STLR (L=0) */
                if(L){
                    uint64_t v=0;
                    if(sz==1) v=__atomic_load_n((uint8_t*)(uintptr_t)addr,__ATOMIC_SEQ_CST);
                    else if(sz==2) v=__atomic_load_n((uint16_t*)(uintptr_t)addr,__ATOMIC_SEQ_CST);
                    else if(sz==4) v=__atomic_load_n((uint32_t*)(uintptr_t)addr,__ATOMIC_SEQ_CST);
                    else v=__atomic_load_n((uint64_t*)(uintptr_t)addr,__ATOMIC_SEQ_CST);
                    set_reg(rt,asize==3,0,v);
                } else {
                    uint64_t v=get_reg(rt,1,0);
                    if(sz==1) __atomic_store_n((uint8_t*)(uintptr_t)addr,(uint8_t)v,__ATOMIC_SEQ_CST);
                    else if(sz==2) __atomic_store_n((uint16_t*)(uintptr_t)addr,(uint16_t)v,__ATOMIC_SEQ_CST);
                    else if(sz==4) __atomic_store_n((uint32_t*)(uintptr_t)addr,(uint32_t)v,__ATOMIC_SEQ_CST);
                    else __atomic_store_n((uint64_t*)(uintptr_t)addr,v,__ATOMIC_SEQ_CST);
                    __atomic_fetch_add(&g_store_gen,1,__ATOMIC_RELAXED);
                }
                cpu.pc=next; continue;
            }
            goto undef;
        }
        if(((insn>>24)&0x3F)==0x38 && ((insn>>21)&1) && ((insn>>10)&3)==0){
            /* AMO: SWP/LDADD/LDCLR/LDEOR/LDSET/LDSMAX/LDSMIN/LDUMAX/LDUMIN/LDAPR */
            int asize=(insn>>30)&3, opc=(insn>>12)&15;
            int rs=(insn>>16)&31, rn=(insn>>5)&31, rt=insn&31;
            uint64_t addr=get_reg(rn,1,1);
            int sz=1<<asize;
            uint64_t srcv=get_reg(rs,1,0);
            uint64_t oldv=0;
            if(opc==12){ /* LDAPR (Rs=31): plain acquire load */
                oldv=rd_mem(addr,sz);
                set_reg(rt,asize==3,0,oldv);
                cpu.pc=next; continue;
            }
            switch(sz){
                case 1: {
                    uint8_t s=(uint8_t)srcv,o2=0;
                    switch(opc){
                        case 0: o2=__atomic_fetch_add((uint8_t*)(uintptr_t)addr,s,__ATOMIC_SEQ_CST); break;
                        case 1: o2=__atomic_fetch_and((uint8_t*)(uintptr_t)addr,(uint8_t)~s,__ATOMIC_SEQ_CST); break;
                        case 2: o2=__atomic_fetch_xor((uint8_t*)(uintptr_t)addr,s,__ATOMIC_SEQ_CST); break;
                        case 3: o2=__atomic_fetch_or((uint8_t*)(uintptr_t)addr,s,__ATOMIC_SEQ_CST); break;
                        case 4: o2=__atomic_fetch_max((int8_t*)(uintptr_t)addr,(int8_t)s,__ATOMIC_SEQ_CST); break;
                        case 5: o2=__atomic_fetch_min((int8_t*)(uintptr_t)addr,(int8_t)s,__ATOMIC_SEQ_CST); break;
                        case 6: o2=__atomic_fetch_max((uint8_t*)(uintptr_t)addr,s,__ATOMIC_SEQ_CST); break;
                        case 7: o2=__atomic_fetch_min((uint8_t*)(uintptr_t)addr,s,__ATOMIC_SEQ_CST); break;
                        case 8: o2=__atomic_exchange_n((uint8_t*)(uintptr_t)addr,s,__ATOMIC_SEQ_CST); break;
                        default: goto undef;
                    }
                    oldv=o2; break; }
                case 2: {
                    uint16_t s=(uint16_t)srcv,o2=0;
                    switch(opc){
                        case 0: o2=__atomic_fetch_add((uint16_t*)(uintptr_t)addr,s,__ATOMIC_SEQ_CST); break;
                        case 1: o2=__atomic_fetch_and((uint16_t*)(uintptr_t)addr,(uint16_t)~s,__ATOMIC_SEQ_CST); break;
                        case 2: o2=__atomic_fetch_xor((uint16_t*)(uintptr_t)addr,s,__ATOMIC_SEQ_CST); break;
                        case 3: o2=__atomic_fetch_or((uint16_t*)(uintptr_t)addr,s,__ATOMIC_SEQ_CST); break;
                        case 4: o2=__atomic_fetch_max((int16_t*)(uintptr_t)addr,(int16_t)s,__ATOMIC_SEQ_CST); break;
                        case 5: o2=__atomic_fetch_min((int16_t*)(uintptr_t)addr,(int16_t)s,__ATOMIC_SEQ_CST); break;
                        case 6: o2=__atomic_fetch_max((uint16_t*)(uintptr_t)addr,s,__ATOMIC_SEQ_CST); break;
                        case 7: o2=__atomic_fetch_min((uint16_t*)(uintptr_t)addr,s,__ATOMIC_SEQ_CST); break;
                        case 8: o2=__atomic_exchange_n((uint16_t*)(uintptr_t)addr,s,__ATOMIC_SEQ_CST); break;
                        default: goto undef;
                    }
                    oldv=o2; break; }
                case 4: {
                    uint32_t s=(uint32_t)srcv,o2=0;
                    switch(opc){
                        case 0: o2=__atomic_fetch_add((uint32_t*)(uintptr_t)addr,s,__ATOMIC_SEQ_CST); break;
                        case 1: o2=__atomic_fetch_and((uint32_t*)(uintptr_t)addr,(uint32_t)~s,__ATOMIC_SEQ_CST); break;
                        case 2: o2=__atomic_fetch_xor((uint32_t*)(uintptr_t)addr,s,__ATOMIC_SEQ_CST); break;
                        case 3: o2=__atomic_fetch_or((uint32_t*)(uintptr_t)addr,s,__ATOMIC_SEQ_CST); break;
                        case 4: o2=__atomic_fetch_max((int32_t*)(uintptr_t)addr,(int32_t)s,__ATOMIC_SEQ_CST); break;
                        case 5: o2=__atomic_fetch_min((int32_t*)(uintptr_t)addr,(int32_t)s,__ATOMIC_SEQ_CST); break;
                        case 6: o2=__atomic_fetch_max((uint32_t*)(uintptr_t)addr,s,__ATOMIC_SEQ_CST); break;
                        case 7: o2=__atomic_fetch_min((uint32_t*)(uintptr_t)addr,s,__ATOMIC_SEQ_CST); break;
                        case 8: o2=__atomic_exchange_n((uint32_t*)(uintptr_t)addr,s,__ATOMIC_SEQ_CST); break;
                        default: goto undef;
                    }
                    oldv=o2; break; }
                default: {
                    uint64_t s=srcv,o2=0;
                    switch(opc){
                        case 0: o2=__atomic_fetch_add((uint64_t*)(uintptr_t)addr,s,__ATOMIC_SEQ_CST); break;
                        case 1: o2=__atomic_fetch_and((uint64_t*)(uintptr_t)addr,~s,__ATOMIC_SEQ_CST); break;
                        case 2: o2=__atomic_fetch_xor((uint64_t*)(uintptr_t)addr,s,__ATOMIC_SEQ_CST); break;
                        case 3: o2=__atomic_fetch_or((uint64_t*)(uintptr_t)addr,s,__ATOMIC_SEQ_CST); break;
                        case 4: o2=__atomic_fetch_max((int64_t*)(uintptr_t)addr,(int64_t)s,__ATOMIC_SEQ_CST); break;
                        case 5: o2=__atomic_fetch_min((int64_t*)(uintptr_t)addr,(int64_t)s,__ATOMIC_SEQ_CST); break;
                        case 6: o2=__atomic_fetch_max((uint64_t*)(uintptr_t)addr,s,__ATOMIC_SEQ_CST); break;
                        case 7: o2=__atomic_fetch_min((uint64_t*)(uintptr_t)addr,s,__ATOMIC_SEQ_CST); break;
                        case 8: o2=__atomic_exchange_n((uint64_t*)(uintptr_t)addr,s,__ATOMIC_SEQ_CST); break;
                        default: goto undef;
                    }
                    oldv=o2; break; }
            }
            __atomic_fetch_add(&g_store_gen,1,__ATOMIC_RELAXED);
            set_reg(rt,asize==3,0,oldv);
            cpu.pc=next; continue;
        }
        /* Load/store unsigned immediate / unscaled / pre-post / register offset */
        if(((insn>>24)&0x3F)==0x39 || ((insn>>24)&0x3F)==0x38){
            int size=(insn>>30)&3, opc=(insn>>22)&3;
            int is_unsigned=((insn>>24)&3)==1;
            int is_reg=((insn>>21)&1)==1 && ((insn>>24)&3)==0;
            int mode=(insn>>10)&3;
            int rn=(insn>>5)&31, rt=insn&31;
            uint64_t base=get_reg(rn,1,1); uint64_t addr; int64_t off=0;
            if(is_unsigned && !((insn>>21)&1)){
                uint32_t imm12=(insn>>10)&0xFFF; addr=base+((uint64_t)imm12<<size);
            } else if(is_reg){
                int rm=(insn>>16)&31, opt=(insn>>13)&7, S=(insn>>12)&1;
                uint64_t rv= rm==31?0:cpu.x[rm];
                switch(opt){ case 2: rv=(uint32_t)rv; break; case 3: break; case 6: break; case 7: rv=(uint64_t)(int64_t)(int32_t)rv; break; case 0: case 4: goto undef; default: break; }
                addr=base+(rv<<(S?size:0));
            } else {
                off=sext((insn>>12)&0x1FF,9);
                addr= (mode==1)? base : base+off; /* post-index accesses base */
            }
            int sz=1<<size; bool is_load=(opc!=0); /* 01 load, 10 load-sext64, 11 load-sext32 */
            bool sign64=(opc==2), sign32=(opc==3);
            if(((insn>>24)&3)==1 && opc==3 && size==3){ goto undef; } /* PRFM */
            if(is_load){
                uint64_t v=rd_mem(addr,sz);
                if(sign64) v=(uint64_t)sext(v,sz*8);
                else if(sign32 && sz<4) v=(uint64_t)(int64_t)sext(v,sz*8);
                else if(sign32) v=(uint64_t)(int32_t)v;
                if(opc==3) set_reg(rt,0,0,v); else set_reg(rt,1,0,v);
                if(sign32) set_reg(rt,0,0,v);
            } else {
                if(opc!=0) goto undef;
                wr_mem(addr,get_reg(rt,1,0),sz);
            }
            if(!is_unsigned && !is_reg){
                if(mode==1) set_reg(rn,1,1,base+off); /* post */
                if(mode==3) set_reg(rn,1,1,base+off); /* pre */
            }
            cpu.pc=next; continue;
        }
        /* REV / CLZ etc (data-processing 1-source, common in libc helpers) */
        if((insn&0x7FE00000)==0x5AC00000){
            int sf=(insn>>31)&1, opc=(insn>>10)&0x3F;
            int rn=(insn>>5)&31, rd=insn&31; uint64_t a=get_reg(rn,sf,0), r=0;
            int bits=sf?64:32;
            switch(opc){
                case 0: { /* RBIT */ uint64_t v=0; for(int i=0;i<bits;i++) if(a>>i&1) v|=1ULL<<(bits-1-i); r=v; break; }
                case 1: { /* REV16 */ uint64_t v=0; for(int i=0;i<bits/16;i++){ uint64_t g=(a>>(i*16))&0xFFFF; v|=((g&0xFF)<<8|(g>>8))<<(i*16);} r=v; break; }
                case 2: if(!sf) r=__builtin_bswap32((uint32_t)a); else r=__builtin_bswap64(a); break; /* REV32/64 */
                case 3: r=__builtin_bswap64(a); break;
                case 4: { int n=0; uint64_t v=a; if(!sf)v&=(uint32_t)v; while(v){n++; v&=v-1;} /* popcount actually */ r=0; for(int i=0;i<bits;i++) if(a>>i&1)r++; (void)n; break; }
                case 5: { uint64_t v=sf?a:(uint32_t)a; int n=0; while(!(v>>63) && n<64){n++; v<<=1;} if(!sf){ n=0; uint32_t w=a; while(!(w>>31)&&n<32){n++;w<<=1;} } r=n; break; }
                case 6: { int n=0; uint64_t v=a; if(!sf)v&=0xFFFFFFFFULL; while(v){n++; v>>=1;} if(n==0)r=0; else r=bits-n; /* CLZ approx */ if(a==0)r=bits; break; }
                case 7: { int n=0; /* CLS */ for(int i=bits-2;i>=0;i--){ if(((a>>i)&1)!=((a>>(i+1))&1)) break; n++; } r=n; break; }
                default: goto undef;
            }
            set_reg(rd,sf,0,r); cpu.pc=next; continue;
        }
        /* ---- scalar FP (single/double) ---- */
        if(((insn>>24)&0xFF)==0x1F){
            /* FMADD family (DP3) */
            int type=(insn>>22)&3, o1=(insn>>21)&1, o2=(insn>>15)&1;
            int rm=(insn>>16)&31, ra=(insn>>10)&31, rn=(insn>>5)&31, rd=insn&31;
            if(type>1) goto undef;
            if(type==0){
                float a=gv_s(rn),b=gv_s(rm),c=gv_s(ra),r;
                if(!o1&&!o2) r=fmaf(a,b,c); else if(!o1&&o2) r=fmaf(a,b,-c);
                else if(o1&&!o2) r=-fmaf(a,b,-c); else r=-fmaf(a,b,c);
                sv_s(rd,r);
            } else {
                double a=gv_d(rn),b=gv_d(rm),c=gv_d(ra),r;
                if(!o1&&!o2) r=fma(a,b,c); else if(!o1&&o2) r=fma(a,b,-c);
                else if(o1&&!o2) r=-fma(a,b,-c); else r=-fma(a,b,c);
                sv_d(rd,r);
            }
            cpu.pc=next; continue;
        }
        if(((insn>>24)&0x7F)==0x1E){
            int type=(insn>>22)&3, sf=(insn>>31)&1;
            int rn=(insn>>5)&31, rd=insn&31;
            /* conversions FP <-> int: bits15-10 == 0 */
            if(((insn>>10)&63)==0){
                int code=(insn>>16)&63;
                if(code==34||code==35){
                    if(type>1) goto undef;
                    int unsig=(code==35);
                    uint64_t iv=get_reg(rn,sf,0); double v;
                    if(unsig) v= sf? (double)iv : (double)(uint32_t)iv;
                    else v= sf? (double)(int64_t)iv : (double)(int32_t)iv;
                    if(type==0) sv_s(rd,(float)v); else sv_d(rd,v);
                    cpu.pc=next; continue;
                }
                if(code>=32 && (code&7)<=1){
                    if(type>1) goto undef;
                    double v= type==0? (double)gv_s(rn) : gv_d(rn);
                    int rmode=((code-32)>>3)&3, unsig=code&1;
                    set_reg(rd,sf,0,fp_to_int(v,sf,unsig,rmode));
                    cpu.pc=next; continue;
                }
                goto undef;
            }
            /* FCSEL */
            if(((insn>>10)&3)==3){
                int rm=(insn>>16)&31, cond=(insn>>12)&15;
                if(type>1) goto undef;
                if(type==0){ if(cond_true(cond)) sv_s(rd,gv_s(rn)); else sv_s(rd,gv_s(rm)); }
                else { if(cond_true(cond)) sv_d(rd,gv_d(rn)); else sv_d(rd,gv_d(rm)); }
                cpu.pc=next; continue;
            }
            /* FCMP / FCMPE */
            if(((insn>>10)&63)==8){
                int rm=(insn>>16)&31; int iszero=(insn>>3)&1;
                if(type>1) goto undef;
                double a= type==0? (double)gv_s(rn):gv_d(rn);
                double b= iszero? 0.0 : (type==0? (double)gv_s(rm):gv_d(rm));
                if(isnan(a)||isnan(b)){ cpu.N=0;cpu.Z=0;cpu.C=0;cpu.V=1; }
                else if(a==b){ cpu.N=0;cpu.Z=1;cpu.C=1;cpu.V=0; }
                else if(a>b){ cpu.N=0;cpu.Z=0;cpu.C=1;cpu.V=0; }
                else { cpu.N=1;cpu.Z=0;cpu.C=0;cpu.V=0; }
                cpu.pc=next; continue;
            }
            /* FMOV immediate */
            if(((insn>>21)&1) && ((insn>>10)&7)==4 && ((insn>>5)&31)==0){
                static const int Etab[8]={1,2,3,4,-3,-2,-1,0};
                uint32_t imm8=(insn>>13)&0xFF;
                double v=ldexp(1.0+(imm8&15)/16.0, Etab[(imm8>>4)&7]);
                if((imm8>>7)&1) v=-v;
                if(type==0) sv_s(rd,(float)v); else if(type==1) sv_d(rd,v); else goto undef;
                cpu.pc=next; continue;
            }
            /* FP DP2 (two source): bits11-10 == 10 */
            if(((insn>>10)&3)==2 && ((insn>>21)&1)){
                int rm=(insn>>16)&31, opc=(insn>>12)&15;
                if(type>1||opc>8) goto undef;
                double a= type==0?(double)gv_s(rn):gv_d(rn);
                double b= type==0?(double)gv_s(rm):gv_d(rm);
                double r=0;
                switch(opc){
                    case 0: r=a*b; break; case 1: r=a/b; break; case 2: r=a+b; break; case 3: r=a-b; break;
                    case 4: r=(isnan(a)||isnan(b))?NAN:fmax(a,b); break;
                    case 5: r=(isnan(a)||isnan(b))?NAN:fmin(a,b); break;
                    case 6: r=isnan(a)?b:isnan(b)?a:fmax(a,b); break;
                    case 7: r=isnan(a)?b:isnan(b)?a:fmin(a,b); break;
                    case 8: r=-(a*b); break;
                }
                if(type==0) sv_s(rd,(float)r); else sv_d(rd,r);
                cpu.pc=next; continue;
            }
            /* FP DP1 (one source): bits15-10 in {16,48} */
            if(((insn>>10)&63)==16 || ((insn>>10)&63)==48){
                int b2016=(insn>>16)&31, b1510=(insn>>10)&63;
                int key=(b2016<<6)|b1510;
                if(type>1) goto undef;
                double a= type==0?(double)gv_s(rn):gv_d(rn); double r=0; int isfrint=0;
                if(b2016==4||b2016==5||b2016==6||b2016==7){
                    /* FRINT family: rmode5 4..7, bit for P/Z/I in b1510 */
                    isfrint=1;
                    if(b2016==4&&b1510==16) r=nearbyint(a);
                    else if(b2016==4&&b1510==48) r=ceil(a);
                    else if(b2016==5&&b1510==16) r=floor(a);
                    else if(b2016==5&&b1510==48) r=trunc(a);
                    else if(b2016==6&&b1510==16) r=round(a);
                    else if(b2016==7) r=nearbyint(a);
                    else goto undef;
                    (void)key;
                } else if(key==16){ r=a; }
                else if(key==48){ r=fabs(a); }
                else if(key==80){ r=-a; }
                else if(key==112){ r=sqrt(a); }
                else if(key==144){ /* FCVT to single (source double) */ if(type!=1) goto undef; sv_s(rd,(float)a); cpu.pc=next; continue; }
                else if(key==176){ /* FCVT to double (source single) */ if(type!=0) goto undef; sv_d(rd,a); cpu.pc=next; continue; }
                else goto undef;
                (void)isfrint;
                if(type==0) sv_s(rd,(float)r); else sv_d(rd,r);
                cpu.pc=next; continue;
            }
            goto undef;
        }
        /* FP instructions not covered above: loud trap */
        if(((insn>>25)&0x7)==0x7 && ((insn>>28)&1)==0 && ((insn>>24)&1)==0){
            /* very rough FP class catcher: 000 111 0x ... */
            if(((insn>>24)&0x1F)==0x07 || ((insn>>27)&0x1F)==0x0E){ fprintf(stderr,"tl-run: unsupported FP/SIMD instruction %08x at pc=%#llx (v1 is integer-only)\n",insn,(unsigned long long)pc); return 126; }
        }

undef:
        fprintf(stderr,"tl-run: unsupported instruction %08x at pc=%#llx (x0=%#llx x1=%#llx sp=%#llx)\n",insn,(unsigned long long)pc,(unsigned long long)cpu.x[0],(unsigned long long)cpu.x[1],(unsigned long long)cpu.sp);
        return 126;
    }
    return (int)(cpu.x[0]&0xFF);
}

static void* guest_thread_entry(void *a){
    ThreadCtx *ctx=(ThreadCtx*)a;
    size_t stacksz=8*1024*1024;
    unsigned char *stk=mmap(NULL,stacksz+0x1000,PROT_READ|PROT_WRITE,MAP_ANON|MAP_PRIVATE,-1,0);
    if(stk==MAP_FAILED) return NULL;
    mprotect(stk,0x1000,PROT_NONE);
    add_region((uint64_t)(uintptr_t)stk,(uint64_t)(uintptr_t)stk+stacksz+0x1000);
    memset(&cpu,0,sizeof(cpu));
    cpu.sp=((uint64_t)(uintptr_t)(stk+0x1000+stacksz)) & ~15ULL;
    cpu.pc=ctx->guest_start;
    cpu.x[0]=ctx->arg;
    cpu.x[30]=0;
    (void)run_interp();
    ctx->retval=cpu.x[0];
    pthread_mutex_lock(&g_threads_lock);
    int should_free=ctx->detached;
    if(should_free) thread_map_remove_locked(ctx);
    pthread_mutex_unlock(&g_threads_lock);
    munmap(stk,stacksz+0x1000);
    void *rv=(void*)(uintptr_t)ctx->retval;
    if(should_free) free(ctx);
    return rv;
}

/* ---------------- .app bundle resolution ---------------- */
static unsigned char* read_all_file(const char*path,size_t*out_sz){
    FILE*f=fopen(path,"rb"); if(!f) return NULL;
    fseek(f,0,SEEK_END); long sz=ftell(f); fseek(f,0,SEEK_SET);
    unsigned char*b=malloc(sz+1); if(fread(b,1,sz,f)!=(size_t)sz){fclose(f);free(b);return NULL;}
    fclose(f); b[sz]=0; *out_sz=sz; return b;
}
static uint64_t be_int(const unsigned char*p,int n){ uint64_t v=0; for(int i=0;i<n;i++) v=(v<<8)|p[i]; return v; }
static int bplist_read_string(const unsigned char*d,size_t sz,size_t off,char*buf,size_t bufsz){
    if(off>=sz) return 0;
    unsigned char marker=d[off]; int type=marker>>4, info=marker&15; size_t pos=off+1; uint64_t len=info;
    if(info==15){ if(pos>=sz) return 0; unsigned char m2=d[pos++]; int nb=1<<(m2&15); if(pos+nb>sz) return 0; len=be_int(d+pos,nb); pos+=nb; }
    if(type==5){ if(pos+len>sz||len>=bufsz) return 0; memcpy(buf,d+pos,len); buf[len]=0; return 1; }
    if(type==6){ if(pos+len*2>sz||len>=bufsz) return 0; for(uint64_t i=0;i<len;i++){ uint16_t c=(d[pos+2*i]<<8)|d[pos+2*i+1]; buf[i]= c<128?(char)c:'?'; } buf[len]=0; return 1; }
    return 0;
}
static char* plist_exec_bplist(const unsigned char*d,size_t sz){
    if(sz<40||memcmp(d,"bplist00",8)) return NULL;
    const unsigned char*tr=d+sz-32;
    int offsz=tr[6], refsz=tr[7];
    uint64_t numobj=be_int(tr+8,8), top=be_int(tr+16,8), offtab=be_int(tr+24,8);
    if(!offsz||!refsz||offtab+numobj*(uint64_t)offsz>sz||top>=numobj) return NULL;
    #define BP_OFF(idx) be_int(d+offtab+(uint64_t)(idx)*offsz,offsz)
    size_t toff=(size_t)BP_OFF(top); if(toff>=sz) return NULL;
    unsigned char marker=d[toff]; if((marker>>4)!=0xD) return NULL;
    int info=marker&15; size_t pos=toff+1; uint64_t count=info;
    if(info==15){ unsigned char m2=d[pos++]; int nb=1<<(m2&15); count=be_int(d+pos,nb); pos+=nb; }
    if(pos+count*2*(size_t)refsz>sz) return NULL;
    char *result=NULL;
    for(uint64_t i=0;i<count;i++){
        uint64_t kref=be_int(d+pos+i*refsz,refsz);
        uint64_t vref=be_int(d+pos+(count+i)*refsz,refsz);
        if(kref>=numobj||vref>=numobj) continue;
        char key[128];
        if(bplist_read_string(d,sz,(size_t)BP_OFF(kref),key,sizeof(key)) && !strcmp(key,"CFBundleExecutable")){
            char val[512];
            if(bplist_read_string(d,sz,(size_t)BP_OFF(vref),val,sizeof(val))) result=strdup(val);
            break;
        }
    }
    #undef BP_OFF
    return result;
}
static char* plist_exec_xml(const char*s){
    const char*k=strstr(s,"CFBundleExecutable"); if(!k) return NULL;
    const char*v=strstr(k,"<string>"); if(!v) return NULL; v+=8;
    const char*e=strchr(v,'<'); if(!e) return NULL;
    size_t len=e-v; if(!len||len>=512) return NULL;
    char*r=malloc(len+1); memcpy(r,v,len); r[len]=0; return r;
}
static char* resolve_app_path(const char*path){
    struct stat st;
    if(stat(path,&st)!=0 || !S_ISDIR(st.st_mode)) return strdup(path);
    char dir[4096]; snprintf(dir,sizeof(dir),"%s",path);
    size_t dl=strlen(dir); while(dl>1&&dir[dl-1]=='/') dir[--dl]=0;
    char plist[4096]; snprintf(plist,sizeof(plist),"%s/Contents/Info.plist",dir);
    char *execname=NULL;
    size_t psz=0; unsigned char*pd=read_all_file(plist,&psz);
    if(pd){ if(psz>=8&&!memcmp(pd,"bplist00",8)) execname=plist_exec_bplist(pd,psz); else execname=plist_exec_xml((char*)pd); free(pd); }
    char cand[4096];
    if(execname){ snprintf(cand,sizeof(cand),"%s/Contents/MacOS/%s",dir,execname); free(execname); return strdup(cand); }
    /* fallback: <BundleName>.app -> Contents/MacOS/<BundleName> */
    const char*base=strrchr(dir,'/'); base=base?base+1:dir;
    char name[512]; snprintf(name,sizeof(name),"%s",base);
    size_t nl=strlen(name); if(nl>4&&!strcmp(name+nl-4,".app")) name[nl-4]=0;
    snprintf(cand,sizeof(cand),"%s/Contents/MacOS/%s",dir,name);
    if(access(cand,F_OK)==0) return strdup(cand);
    fprintf(stderr,"tl-run: %s is a bundle but no CFBundleExecutable found in Contents/Info.plist\n",path);
    return NULL;
}

/* ---------------- setup & main ---------------- */

/* ---- exports trie + guest dep image loading ---- */
static const unsigned char* trie_uleb(const unsigned char*p,const unsigned char*end,uint64_t*v){
    uint64_t r=0; int sh=0;
    while(p<end){ unsigned char b=*p++; r|=(uint64_t)(b&0x7F)<<sh; if(!(b&0x80)){ *v=r; return p; } sh+=7; if(sh>63) break; }
    *v=r; return p;
}
static void trie_walk(const unsigned char*trie,size_t sz,size_t node_off,char*prefix,size_t plen,uint64_t image_actual){
    if(node_off>=sz) return;
    const unsigned char*end=trie+sz;
    const unsigned char*p=trie+node_off;
    uint64_t term_size=0; p=trie_uleb(p,end,&term_size);
    const unsigned char*term_start=p;
    if(term_size>0){
        const unsigned char*q=term_start; uint64_t flags=0,addr=0;
        q=trie_uleb(q,end,&flags);
        if(flags&0x10){ uint64_t stub=0,res=0; q=trie_uleb(q,end,&stub); q=trie_uleb(q,end,&res); addr=stub; }
        else q=trie_uleb(q,end,&addr);
        prefix[plen]=0;
        guest_sym_add(prefix,image_actual+addr);
    }
    const unsigned char*cp=term_start+term_size;
    if(cp>=end) return;
    int nchild=*cp++;
    for(int i=0;i<nchild;i++){
        const unsigned char*lp=cp;
        while(lp<end && *lp) lp++;
        size_t llen=(size_t)(lp-cp);
        if(plen+llen>=1024) return;
        memcpy(prefix+plen,cp,llen);
        uint64_t child_off=0; cp=trie_uleb(lp+1,end,&child_off);
        trie_walk(trie,sz,(size_t)child_off,prefix,plen+llen,image_actual); /* child offsets are absolute from trie start */
        if(cp>=end) break;
    }
}
static void register_exports_current(void){
    if(!g_exports_off||!g_exports_size||!g_file) return;
    char prefix[1024]={0};
    /* exports trie keys may or may not carry the Mach-O leading underscore;
       register both spellings pointing at the same guest address. */
    int before=g_nguest_syms;
    trie_walk(g_file+g_slice_off+g_exports_off,g_exports_size,0,prefix,0,g_image_actual);
    for(int i=before;i<g_nguest_syms;i++){
        char tmp[1024];
        if(g_guest_syms[i].name[0]!='_'){ snprintf(tmp,sizeof(tmp),"_");
            /* register underscore variant too */
            char *alt=malloc(strlen(g_guest_syms[i].name)+2); alt[0]='_'; strcpy(alt+1,g_guest_syms[i].name);
            if(!guest_sym_lookup(alt)&&g_nguest_syms<MAX_GUEST_SYMS){ g_guest_syms[g_nguest_syms].name=alt; g_guest_syms[g_nguest_syms].addr=g_guest_syms[i].addr; g_nguest_syms++; }
            else free(alt);
        }
    }
    if(getenv("TL_DEBUG_INITS")) fprintf(stderr,"DEBUG exports registered: %d total guest syms=%d\n",g_nguest_syms-before,g_nguest_syms);
}
static int apply_image_binds(void){
    for(int i=0;i<g_nsegs;i++){ struct segment_command_64*s=g_segs[i]; if(!strcmp(s->segname,"__PAGEZERO")||!s->vmsize)continue; uint64_t a=s->vmaddr+g_slide, sz=align_up(s->vmsize,0x1000); mprotect((void*)(uintptr_t)a,sz,PROT_READ|PROT_WRITE); }
    int applied=0;
    if(g_chained_off){ int r=apply_chained(); if(r<0) return -1; applied=(r>0); }
    if(g_rebase_size && apply_bind_stream(g_rebase_off,g_rebase_size,1)<0) return -1;
    if(g_bind_size) { if(apply_bind_stream(g_bind_off,g_bind_size,0)<0) return -1; applied=1; }
    if(g_weak_size && apply_bind_stream(g_weak_off,g_weak_size,0)<0) return -1;
    if(g_lazy_size && apply_bind_stream(g_lazy_off,g_lazy_size,0)<0) return -1;
    if(!applied) apply_indirect_fallback();
    for(int i=0;i<g_nsegs;i++){ struct segment_command_64*s=g_segs[i]; if(!strcmp(s->segname,"__PAGEZERO")||!s->vmsize)continue; uint64_t a=s->vmaddr+g_slide, sz=align_up(s->vmsize,0x1000); mprotect((void*)(uintptr_t)a,sz,prot_of(s->initprot)); }
    return 0;
}
typedef struct {
    unsigned char *file; size_t filesize; uint64_t slice_off; const struct mach_header_64 *hdr;
    struct segment_command_64 *segs[64]; int nsegs;
    struct section_64 *sections[1024]; int nsections;
    uint64_t entry_pref,image_pref_base,slide,image_actual,routines_init_pref;
    uint32_t chained_off,chained_size,bind_off,bind_size,weak_off,weak_size,lazy_off,lazy_size,rebase_off,rebase_size;
    uint32_t symoff,nsyms,stroff,strsize,indirect_off,nindirect,exports_off,exports_size;
    char *libs[32]; void *libhandles[32]; int nlibs;
    char *rpaths[16]; int nrpaths;
} LoaderSnap;
static void snap_save(LoaderSnap*s){
    s->file=g_file; s->filesize=g_filesize; s->slice_off=g_slice_off; s->hdr=g_hdr;
    memcpy(s->segs,g_segs,sizeof(g_segs)); s->nsegs=g_nsegs;
    memcpy(s->sections,g_sections,sizeof(g_sections)); s->nsections=g_nsections;
    s->entry_pref=g_entry_pref; s->image_pref_base=g_image_pref_base; s->slide=g_slide; s->image_actual=g_image_actual; s->routines_init_pref=g_routines_init_pref;
    s->chained_off=g_chained_off; s->chained_size=g_chained_size;
    s->bind_off=g_bind_off; s->bind_size=g_bind_size; s->weak_off=g_weak_off; s->weak_size=g_weak_size;
    s->lazy_off=g_lazy_off; s->lazy_size=g_lazy_size; s->rebase_off=g_rebase_off; s->rebase_size=g_rebase_size;
    s->symoff=g_symoff; s->nsyms=g_nsyms; s->stroff=g_stroff; s->strsize=g_strsize;
    s->indirect_off=g_indirect_off; s->nindirect=g_nindirect; s->exports_off=g_exports_off; s->exports_size=g_exports_size;
    memcpy(s->libs,g_libs,sizeof(g_libs)); memcpy(s->libhandles,g_libhandles,sizeof(g_libhandles)); s->nlibs=g_nlibs;
    memcpy(s->rpaths,g_rpaths,sizeof(g_rpaths)); s->nrpaths=g_nrpaths;
}
static void snap_restore(LoaderSnap*s){
    g_file=s->file; g_filesize=s->filesize; g_slice_off=s->slice_off; g_hdr=s->hdr;
    memcpy(g_segs,s->segs,sizeof(g_segs)); g_nsegs=s->nsegs;
    memcpy(g_sections,s->sections,sizeof(g_sections)); g_nsections=s->nsections;
    g_entry_pref=s->entry_pref; g_image_pref_base=s->image_pref_base; g_slide=s->slide; g_image_actual=s->image_actual; g_routines_init_pref=s->routines_init_pref;
    g_chained_off=s->chained_off; g_chained_size=s->chained_size;
    g_bind_off=s->bind_off; g_bind_size=s->bind_size; g_weak_off=s->weak_off; g_weak_size=s->weak_size;
    g_lazy_off=s->lazy_off; g_lazy_size=s->lazy_size; g_rebase_off=s->rebase_off; g_rebase_size=s->rebase_size;
    g_symoff=s->symoff; g_nsyms=s->nsyms; g_stroff=s->stroff; g_strsize=s->strsize;
    g_indirect_off=s->indirect_off; g_nindirect=s->nindirect; g_exports_off=s->exports_off; g_exports_size=s->exports_size;
    memcpy(g_libs,s->libs,sizeof(g_libs)); memcpy(g_libhandles,s->libhandles,sizeof(g_libhandles)); g_nlibs=s->nlibs;
    memcpy(g_rpaths,s->rpaths,sizeof(g_rpaths)); g_nrpaths=s->nrpaths;
}
static LoaderSnap* dep_phase1(const char*path){
    if(getenv("TL_DEBUG_INITS")) fprintf(stderr,"DEBUG load_dep_image %s\n",path);
    LoaderSnap snap; snap_save(&snap);
    LoaderSnap *ds=NULL;
    if(getenv("TL_DEBUG_INITS")) fprintf(stderr,"DEBUG dep load_file...\n");
    if(load_file(path) && map_guest()){
        if(getenv("TL_DEBUG_INITS")) fprintf(stderr,"DEBUG dep mapped actual=%#llx slide=%#llx nsegs=%d\n",(unsigned long long)g_image_actual,(unsigned long long)g_slide,g_nsegs);
        register_exports_current();
        if(g_routines_init_pref && g_ndep_inits<512) g_dep_inits[g_ndep_inits++]=g_routines_init_pref;
        for(int si=0;si<g_nsections;si++){
            struct section_64 *sec=g_sections[si];
            uint32_t stype=sec->flags&SECTION_TYPE;
            if(stype==S_INIT_FUNC_OFFSETS){
                uint32_t *arr=(uint32_t*)(uintptr_t)(sec->addr+g_slide);
                for(uint64_t i=0;i<sec->size/4 && g_ndep_inits<512;i++) g_dep_inits[g_ndep_inits++]=g_image_actual+arr[i];
            } else if(stype==S_MOD_INIT_FUNC_POINTERS){
                uint64_t *arr=(uint64_t*)(uintptr_t)(sec->addr+g_slide);
                for(uint64_t i=0;i<sec->size/8 && g_ndep_inits<512;i++) if(arr[i]) g_dep_inits[g_ndep_inits++]=arr[i];
            }
        }
        ds=malloc(sizeof(*ds)); snap_save(ds);
        g_dep_images_count++;
        if(getenv("TL_DEBUG_INITS")) fprintf(stderr,"DEBUG dep exports done (phase1)\n");
    }
    snap_restore(&snap);
    return ds;
}
static int dep_phase2(LoaderSnap*ds){
    LoaderSnap main_snap; snap_save(&main_snap);
    snap_restore(ds);
    if(getenv("TL_DEBUG_INITS")) fprintf(stderr,"DEBUG dep applying binds chained=%u bind=%u\n",g_chained_off,g_bind_size);
    int ok=(apply_image_binds()==0);
    if(getenv("TL_DEBUG_INITS")) fprintf(stderr,"DEBUG dep binds ok=%d\n",ok);
    snap_restore(&main_snap);
    return ok;
}
static int is_system_libname(const char*n){
    return strstr(n,"/usr/lib/libSystem")||strstr(n,"/usr/lib/libobjc")||strstr(n,"/System/Library/Frameworks/")||strstr(n,"/usr/lib/libc++")||strstr(n,"/usr/lib/libgcc")||!strcmp(n,"libSystem.B.dylib");
}
static int search_basename_rec(const char*dir,int depth,const char*base,char*out,size_t outsz){
    if(depth<0) return 0;
    DIR *d=opendir(dir); if(!d) return 0;
    int found=0;
    struct dirent *e;
    while(!found && (e=readdir(d))){
        if(!strcmp(e->d_name,".")||!strcmp(e->d_name,"..")) continue;
        char pth[4096]; snprintf(pth,sizeof(pth),"%s/%s",dir,e->d_name);
        struct stat st;
        if(stat(pth,&st)!=0) continue;
        if(S_ISREG(st.st_mode) && !strcmp(e->d_name,base)){ snprintf(out,outsz,"%s",pth); found=1; }
        else if(S_ISDIR(st.st_mode)) found=search_basename_rec(pth,depth-1,base,out,outsz);
    }
    closedir(d);
    return found;
}
static void path_dirname(const char*path,char*out,size_t outsz){
    snprintf(out,outsz,"%s",path);
    char *s=strrchr(out,'/'); if(s) *s=0; else snprintf(out,outsz,".");
}
static char* find_guest_lib(const char*install,const char*loader_dir,const char*exec_dir,const char*root){
    const char*base=strrchr(install,'/'); base=base?base+1:install;
    char cand[4096];
    #define TRY_EXPR(...) do{ snprintf(cand,sizeof(cand),__VA_ARGS__); if(access(cand,F_OK)==0) return strdup(cand); }while(0)
    if(install[0]=='/') TRY_EXPR("%s",install);
    const char *tok;
    if((tok=strstr(install,"@@HOMEBREW_CELLAR@@"))) TRY_EXPR("%s%s",root,tok+strlen("@@HOMEBREW_CELLAR@@"));
    if((tok=strstr(install,"@@HOMEBREW_PREFIX@@"))) TRY_EXPR("%s%s",root,tok+strlen("@@HOMEBREW_PREFIX@@"));
    if(!strncmp(install,"@rpath/",7)){
        for(int i=0;i<g_nrpaths;i++){
            char rp[4096]; snprintf(rp,sizeof(rp),"%s",g_rpaths[i]);
            char *p1;
            if((p1=strstr(rp,"@executable_path"))) { char tmp[4096]; snprintf(tmp,sizeof(tmp),"%s%s%s",exec_dir,rp,p1+strlen("@executable_path")); snprintf(rp,sizeof(rp),"%s",tmp); }
            if((p1=strstr(rp,"@loader_path"))) { char tmp[4096]; snprintf(tmp,sizeof(tmp),"%s%s%s",loader_dir,rp,p1+strlen("@loader_path")); snprintf(rp,sizeof(rp),"%s",tmp); }
            TRY_EXPR("%s/%s",rp,install+7);
        }
        TRY_EXPR("%s/../lib/%s",loader_dir,base);
        TRY_EXPR("%s/../lib/%s",exec_dir,base);
    }
    if(!strncmp(install,"@loader_path/",13)) TRY_EXPR("%s/%s",loader_dir,install+13);
    if(!strncmp(install,"@executable_path/",17)) TRY_EXPR("%s/%s",exec_dir,install+17);
    if(install[0]!='/') TRY_EXPR("%s/%s",loader_dir,install);
    #undef TRY_EXPR
    if(search_basename_rec(root,6,base,cand,sizeof(cand))) return strdup(cand);
    return NULL;
}
static void load_guest_deps(const char*exec_path){
    char exec_dir[4096]; path_dirname(exec_path,exec_dir,sizeof(exec_dir));
    char root[4096]; snprintf(root,sizeof(root),"%s/../../..",exec_dir); /* <root>/<formula>/<ver>/bin -> <root> */
    typedef struct { char *install; char *loader_dir; } DepItem;
    DepItem *queue=NULL; int nq=0,capq=0;
    LoaderSnap *dep_snaps[64]; int g_nsnaps=0;
    char *loaded[128]; int nloaded=0;
    #define PUSH_DEP(inst,ldir) do{ if(nq>=capq){capq=capq?capq*2:16; queue=realloc(queue,capq*sizeof(DepItem));} queue[nq].install=strdup(inst); queue[nq].loader_dir=strdup(ldir); nq++; }while(0)
    int main_nlibs=g_nlibs;
    for(int i=0;i<main_nlibs;i++) if(!is_system_libname(g_libs[i])) PUSH_DEP(g_libs[i],exec_dir);
    for(int qi=0;qi<nq;qi++){
        const char *install=queue[qi].install;
        int seen=0; for(int i=0;i<nloaded;i++) if(!strcmp(loaded[i],install)) seen=1;
        if(seen) continue;
        if(nloaded<128) loaded[nloaded++]=strdup(install);
        char *cand=find_guest_lib(install,queue[qi].loader_dir,exec_dir,root);
        if(cand){ char rp[4096]; if(realpath(cand,rp)){ free(cand); cand=strdup(rp); } }
        if(getenv("TL_DEBUG_INITS")) fprintf(stderr,"DEBUG dep install=%s cand=%s\n",install,cand?cand:"(null)");
        if(!cand) continue;
        seen=0; for(int i=0;i<nloaded;i++) if(!strcmp(loaded[i],cand)) seen=1;
        if(seen){ free(cand); continue; }
        if(nloaded<128) loaded[nloaded++]=strdup(cand);
        int before_libs=g_nlibs;
        LoaderSnap *ds=dep_phase1(cand);
        if(ds){
            if(g_nsnaps<64) dep_snaps[g_nsnaps++]=ds; else free(ds);
            char depdir[4096]; path_dirname(cand,depdir,sizeof(depdir));
            /* dep libs were appended to g_libs during load_file but snapshot
               restore truncated them; re-read from ds (its saved libs list) */
            for(int j=before_libs;j<ds->nlibs;j++) if(!is_system_libname(ds->libs[j])) PUSH_DEP(ds->libs[j],depdir);
        }
        free(cand);
    }
    for(int i=0;i<g_nsnaps;i++){ dep_phase2(dep_snaps[i]); free(dep_snaps[i]); }
    #undef PUSH_DEP
    for(int i=0;i<nq;i++){ free(queue[i].install); free(queue[i].loader_dir); }
    free(queue);
    for(int i=0;i<nloaded;i++) free(loaded[i]);
}

static int run_mode(const char*path,int guest_argc,char**guest_argv){
    if(getenv("TL_TRACE")) g_trace=true;
    if(getenv("TL_TRACE_IMPORTS")) g_trace_imports=true;
    const char *ms=getenv("TL_MAX_STEPS"); if(ms) g_max_steps=strtoull(ms,NULL,10);
    if(!load_file(path)){ fprintf(stderr,"tl-run: failed to load %s as arm64 Mach-O\n",path); return 126; }
    if(!map_guest()) return 126;
    {
        char rp[4096];
        g_guest_exec_path = realpath(path,rp)? strdup(rp) : strdup(path);
        g_guest_image_actual = g_image_actual;
    }
    register_exports_current();
    load_guest_deps(path);
    if(apply_image_binds()<0) return 126;
    /* guest stack */
    size_t stacksz=8*1024*1024;
    unsigned char *stk=mmap(NULL,stacksz+0x1000,PROT_READ|PROT_WRITE,MAP_ANON|MAP_PRIVATE,-1,0);
    if(stk==MAP_FAILED){ perror("tl-run: stack mmap"); return 126; }
    mprotect(stk,0x1000,PROT_NONE);
    add_region((uint64_t)(uintptr_t)stk,(uint64_t)(uintptr_t)stk+stacksz+0x1000);
    uint64_t sp=(uint64_t)(uintptr_t)(stk+0x1000+stacksz);
    /* build strings + argv/envp arrays on guest stack (for crt1-style and register ABI) */
    uint64_t *strptrs_env[256]; int nenv=0; for(char**e=environ;*e&&nenv<200;e++) strptrs_env[nenv++]=(uint64_t*)(uintptr_t)0;
    /* layout from top: strings, then arrays */
    char *cur=(char*)sp;
    /* env strings */
    uint64_t env_str[256]={0};
    for(int i=0;i<nenv;i++){ size_t l=strlen(environ[i])+1; cur-=l; memcpy(cur,environ[i],l); env_str[i]=(uint64_t)(uintptr_t)cur; }
    uint64_t arg_str[256]={0};
    for(int i=guest_argc-1;i>=0;i--){ size_t l=strlen(guest_argv[i])+1; cur-=l; memcpy(cur,guest_argv[i],l); arg_str[i]=(uint64_t)(uintptr_t)cur; }
    cur=(char*)((uintptr_t)cur & ~15ULL);
    /* arrays: [argc][argv...][NULL][envp...][NULL][apple...][NULL] at sp0 */
    int napple=0; const char *applev[2]={NULL,NULL};
    uint64_t total=1+(guest_argc+1)+(nenv+1)+(napple+1);
    cur-= total*8; cur=(char*)((uintptr_t)cur & ~15ULL);
    uint64_t *arr=(uint64_t*)cur; int k=0;
    uint64_t sp0=(uint64_t)(uintptr_t)cur;
    arr[k++]=(uint64_t)guest_argc;
    for(int i=0;i<guest_argc;i++) arr[k++]=arg_str[i]; arr[k++]=0;
    for(int i=0;i<nenv;i++) arr[k++]=env_str[i]; arr[k++]=0;
    for(int i=0;i<napple;i++) arr[k++]=(uint64_t)(uintptr_t)applev[i]; arr[k++]=0;
    (void)strptrs_env;
    memset(&cpu,0,sizeof(cpu));
    cpu.sp=sp0; cpu.pc=g_entry_pref;
    cpu.x[0]=(uint64_t)guest_argc;
    cpu.x[1]=sp0+8;                       /* argv */
    cpu.x[2]=sp0+8+(guest_argc+1)*8;     /* envp */
    cpu.x[3]=cpu.x[2]+(nenv+1)*8;        /* apple */
    cpu.x[29]=0; cpu.x[30]=0;             /* LR sentinel: ret to 0 ends run */
    {
        /* dyld initializers: LC_ROUTINES, then __init_offsets / __mod_init_func */
        uint64_t inits[512]; int ninits=0;
        for(int i=0;i<g_ndep_inits && ninits<512;i++) inits[ninits++]=g_dep_inits[i];
        if(g_routines_init_pref && ninits<512) inits[ninits++]=g_routines_init_pref;
        for(int si=0;si<g_nsections;si++){
            struct section_64 *sec=g_sections[si];
            uint32_t stype=sec->flags&SECTION_TYPE;
            if(stype==S_INIT_FUNC_OFFSETS){
                uint32_t *arr=(uint32_t*)(uintptr_t)(sec->addr+g_slide);
                for(uint64_t i=0;i<sec->size/4 && ninits<512;i++) inits[ninits++]=g_image_actual+arr[i];
            } else if(stype==S_MOD_INIT_FUNC_POINTERS){
                uint64_t *arr=(uint64_t*)(uintptr_t)(sec->addr+g_slide);
                for(uint64_t i=0;i<sec->size/8 && ninits<512;i++) if(arr[i]) inits[ninits++]=arr[i];
            }
        }
        if(getenv("TL_DEBUG_INITS")){ fprintf(stderr,"DEBUG slide=%#llx actual=%#llx prefbase=%#llx ninits=%d\n",(unsigned long long)g_slide,(unsigned long long)g_image_actual,(unsigned long long)g_image_pref_base,ninits); for(int ii=0;ii<ninits;ii++) fprintf(stderr,"DEBUG init[%d]=%#llx\n",ii,(unsigned long long)inits[ii]); }
        for(int ii=0;ii<ninits;ii++){
            Cpu saved; memcpy(&saved,&cpu,sizeof(cpu));
            cpu.pc=inits[ii]; cpu.x[30]=0;
            int irc=run_interp();
            if(irc<0 || cpu.pc!=0){ fprintf(stderr,"tl-run: initializer %#llx failed (rc=%d)\n",(unsigned long long)inits[ii],irc); return irc>=0?126:irc; }
            memcpy(&cpu,&saved,sizeof(cpu));
        }
        int rc=run_interp();
        if(rc>=0 && cpu.pc==0) drain_atexit_filtered(0);
        return rc;
    }
}
static void usage(const char*prog){
    fprintf(stderr,"Usage:\n  %s run <arm64-mach-o> [args...]\n  %s info <arm64-mach-o>\n  %s imports <arm64-mach-o>\nEnv: TL_TRACE=1 TL_TRACE_IMPORTS=1 TL_MAX_STEPS=N\n",prog,prog,prog);
}
int main(int argc,char**argv){
    const char *base=strrchr(argv[0],'/'); base=base?base+1:argv[0];
    const char *mode=NULL; int start=1;
    if(strstr(base,"tl-info")){ mode="info"; }
    else if(strstr(base,"tl-list")){ mode="imports"; }
    else if(strstr(base,"tl-run")){ mode="run"; }
    else if(argc>1 && (!strcmp(argv[1],"run")||!strcmp(argv[1],"info")||!strcmp(argv[1],"imports"))){ mode=argv[1]; start=2; }
    else if(argc>1){ mode="run"; }
    else { usage(argv[0]); return 2; }
    if(argc<=start){ usage(argv[0]); return 2; }
    const char *path=argv[start];
    char *resolved=resolve_app_path(path);
    if(!resolved) return 126;
    path=resolved; argv[start]=resolved;
    if(!strcmp(mode,"info")) return info_mode(path);
    if(!strcmp(mode,"imports")){ 
        if(!load_file(path)) return 126;
        for(uint32_t i=0;i<g_nsyms;i++){ struct nlist_64*s=(void*)(g_file+g_slice_off+g_symoff+(uint64_t)i*16); if((s->n_type&N_TYPE)==N_UNDF) printf("libSystem %s\n",sym_name(i)); }
        if(g_chained_off){ struct dyld_chained_fixups_header*h=(void*)(g_file+g_slice_off+g_chained_off); for(uint32_t i=0;i<h->imports_count;i++){ const char*nm=NULL; if(h->imports_format==1){ struct dyld_chained_import*im=(void*)(g_file+g_slice_off+g_chained_off+h->imports_offset+i*sizeof(struct dyld_chained_import)); nm=(const char*)(g_file+g_slice_off+g_chained_off+h->symbols_offset+im->name_offset);} else if(h->imports_format==2){ struct dyld_chained_import_addend*im=(void*)(g_file+g_slice_off+g_chained_off+h->imports_offset+i*sizeof(struct dyld_chained_import_addend)); nm=(const char*)(g_file+g_slice_off+g_chained_off+h->symbols_offset+im->name_offset);} if(nm)printf("libSystem %s\n",nm);} }
        return 0;
    }
    /* run: guest argv0 = path as given */
    char **gargv=argv+start; int gargc=argc-start;
    return run_mode(path,gargc,gargv);
}
