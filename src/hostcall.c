#include "tl.h"

/* ---------------- imports ---------------- */
Import g_imports[MAX_IMPORTS]; int g_nimports=0;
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
pthread_mutex_t g_imports_lock = PTHREAD_MUTEX_INITIALIZER;
char *g_libs[32]; int g_nlibs=0;
#define MAX_GUEST_SYMS 200000
GuestSym g_guest_syms[MAX_GUEST_SYMS]; int g_nguest_syms=0;
#define GUEST_SYM_HASH_SIZE 262144
int32_t g_guest_hash[GUEST_SYM_HASH_SIZE];
int g_guest_hash_init=0;
static unsigned guest_sym_hash(const char *s){ unsigned h=2166136261u; while(*s){ h^=(unsigned char)*s++; h*=16777619u; } return h&(GUEST_SYM_HASH_SIZE-1); }
static void* tl_tlv_bootstrap_impl(void*desc);
static void* tl_tlv_bootstrap_host(void*desc){ return tl_tlv_bootstrap_impl(desc); }
int64_t run_guest_fn2(uint64_t fn,uint64_t a0,uint64_t a1);
TlvDesc g_tlv[8192]; int g_ntlv=0; int g_tlv_key_counter=0, g_tlv_image_counter=0;
_Thread_local unsigned char *tl_tcb_ptr=NULL;
uint64_t guest_sym_lookup(const char *name){
    if(!g_guest_hash_init){ memset(g_guest_hash,0xFF,sizeof(g_guest_hash)); g_guest_hash_init=1; }
    unsigned h=guest_sym_hash(name);
    for(int probe=0;probe<1024;probe++){
        int32_t idx=g_guest_hash[(h+probe)&(GUEST_SYM_HASH_SIZE-1)];
        if(idx<0) return 0;
        if(!strcmp(g_guest_syms[idx].name,name)) return g_guest_syms[idx].addr;
    }
    return 0;
}
GuestSym *g_dl_capture=NULL; int g_dl_capture_n=0, g_dl_capture_cap=0, g_dl_capture_on=0;
void guest_sym_add(const char *name,uint64_t addr){
    if(getenv("TL_TRACE_DL")&&strstr(name,"ensureSlot")) fprintf(stderr,"tl-run: sym_add ensureSlot name=%s addr=%#llx existing=%#llx\n",name,(unsigned long long)addr,(unsigned long long)guest_sym_lookup(name));
    if(!addr) return;
    if(g_dl_capture_on){
        if(g_dl_capture_n>=g_dl_capture_cap){ g_dl_capture_cap=g_dl_capture_cap?g_dl_capture_cap*2:256; g_dl_capture=realloc(g_dl_capture,g_dl_capture_cap*sizeof(GuestSym)); }
        g_dl_capture[g_dl_capture_n].name=strdup(name);
        g_dl_capture[g_dl_capture_n].addr=addr;
        g_dl_capture_n++;
    }
    if(g_nguest_syms>=MAX_GUEST_SYMS) return;
    /* first-wins via hash membership test */
    if(!g_guest_hash_init){ memset(g_guest_hash,0xFF,sizeof(g_guest_hash)); g_guest_hash_init=1; }
    if(guest_sym_lookup(name)) return;
    int32_t slot=(int32_t)g_nguest_syms;
    g_guest_syms[g_nguest_syms].name=strdup(name);
    g_guest_syms[g_nguest_syms].addr=addr;
    g_nguest_syms++;
    unsigned h=guest_sym_hash(name);
    int inserted=0;
    for(int probe=0;probe<1024;probe++){
        unsigned pos=(h+probe)&(GUEST_SYM_HASH_SIZE-1);
        if(g_guest_hash[pos]<0){ g_guest_hash[pos]=slot; inserted=1; break; }
    }
    if(!inserted&&getenv("TL_TRACE_DL")) fprintf(stderr,"tl-run: sym_add HASH INSERT FAILED name=%.80s nguest=%d\n",name,g_nguest_syms);
}
void* g_libhandles[32];
char *g_guest_exec_path=NULL;
uint64_t g_guest_image_actual=0;
int g_dep_images_count=0;
void* resolve_symbol(const char *sym){
    pthread_mutex_lock(&g_imports_lock);
    const char *name=sym; if(name[0]=='_') name++; /* Mach-O leading underscore */
    for(int i=0;i<g_nimports;i++) if(!strcmp(g_imports[i].name,name)){ void *f=g_imports[i].fn; pthread_mutex_unlock(&g_imports_lock); return f; }
    if(!strcmp(name,"_tlv_bootstrap")||!strcmp(name,"tlv_bootstrap")){
        if(g_nimports<MAX_IMPORTS){ g_imports[g_nimports].name=strdup(name); g_imports[g_nimports].fn=(void*)tl_tlv_bootstrap_host; g_imports[g_nimports].warned=0; g_nimports++; }
        void *f=(void*)tl_tlv_bootstrap_host; pthread_mutex_unlock(&g_imports_lock); return f;
    }
    if(!strncmp(name,"SDL",3)){
        static void *sdl2h=NULL,*sdl3h=NULL; static int sdl_tried=0;
        if(!sdl_tried){ sdl_tried=1;
            sdl2h=dlopen("/usr/local/lib/libSDL2-2.0.0.dylib",RTLD_NOW|RTLD_GLOBAL);
            sdl3h=dlopen("/usr/local/lib/libSDL3.dylib",RTLD_NOW|RTLD_GLOBAL);
            if(getenv("TL_TRACE_DL")) fprintf(stderr,"tl-run: host SDL tier compat=%p sdl3=%p\n",sdl2h,sdl3h);
        }
        void *sfn=NULL;
        if(sdl2h) sfn=dlsym(sdl2h,name);
        if(!sfn&&sdl3h) sfn=dlsym(sdl3h,name);
        if(sfn){
            if(g_trace_imports) fprintf(stderr,"tl-run: import %s -> hostSDL %p\n",sym,sfn);
            if(g_nimports<MAX_IMPORTS){ g_imports[g_nimports].name=strdup(name); g_imports[g_nimports].fn=sfn; g_imports[g_nimports].warned=0; g_nimports++; }
            pthread_mutex_unlock(&g_imports_lock); return sfn;
        }
    }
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
const char* import_name_for_pc(uint64_t pc){
    if(in_regions(pc,1)) return NULL; /* guest code address, not a host import */
    pthread_mutex_lock(&g_imports_lock);
    const char *res=NULL;
    for(int i=0;i<g_nimports;i++) if((uint64_t)(uintptr_t)g_imports[i].fn==pc){ res=g_imports[i].name; break; }
    pthread_mutex_unlock(&g_imports_lock);
    return res;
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
static uint64_t guest_stack_slot(uint64_t sp,int idx){
    uint64_t a=sp+(uint64_t)idx*8;
    if(!in_regions(a,8)) return 0;
    uint64_t v=0;
    if(sigsetjmp(g_fault_jb,1)) return 0;
    g_fault_armed=1; memcpy(&v,(void*)(uintptr_t)a,8); g_fault_armed=0;
    return v;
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
        if(fmt[j]=='*'){ GP_OR_STACK(guest_stack_slot(cpu.sp,slot++)); j++; } else while(isdigit((unsigned char)fmt[j]))j++;
        if(fmt[j]=='.'){ j++; if(fmt[j]=='*'){GP_OR_STACK(guest_stack_slot(cpu.sp,slot++));j++;} else while(isdigit((unsigned char)fmt[j]))j++; }
        while(fmt[j]&&strchr("hljzt",fmt[j])) j++;
        if(fmt[j]=='L') j++;
        char c=fmt[j];
        if(!c) break;
        if(strchr("fFeEgGaA",c)){
            uint64_t v=guest_stack_slot(cpu.sp,slot++);
            if(nfp<8) fp[nfp++]=v; else if(ns<16) sbuf[ns++]=v;
        } else if(strchr("diouxXcspn",c)){
            GP_OR_STACK(guest_stack_slot(cpu.sp,slot++));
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
typedef const char *(*tl_selname_fn)(void*);
typedef int (*tl_addmeth_fn)(void*, void*, void*, const char*);
typedef int (*tl_addivar_fn)(void*, const char*, unsigned long, unsigned char, const char*);
typedef void *(*tl_allocpair_fn)(void*, const char*, unsigned long);
typedef void (*tl_regpair_fn)(void*);
typedef void *(*tl_createinst_fn)(void*, unsigned long);
typedef void (*tl_setivar_fn)(void*, void*, void*);
typedef void *(*tl_getivar_fn)(void*, void*);
typedef long (*tl_msgsend_fn)(void*, void*, ...);
static tl_selname_fn p_sel_getName_fn;
static tl_objclass_fn p_objc_getClass_fn;
static tl_addmeth_fn p_class_addMethod_fn;
static tl_addivar_fn p_class_addIvar_fn;
static tl_allocpair_fn p_allocateClassPair_fn;
static tl_regpair_fn p_registerClassPair_fn;
static tl_createinst_fn p_class_createInstance_fn;
static tl_setivar_fn p_object_setIvar_fn;
static tl_getivar_fn p_object_getIvar_fn;
static tl_msgsend_fn p_objc_msgSend_fn;
static tl_msgsend_fn p_objc_msgSend_stret_fn;
typedef unsigned long (*tl_getinstsize_fn)(void*);
static tl_getinstsize_fn p_class_getInstanceSize_fn;
typedef unsigned char (*tl_ismeta_fn)(void*);
typedef void *(*tl_getsuper_fn)(void*);
static tl_getsuper_fn p_class_getSuperclass_fn;
static int tl_class_is_kind(uint64_t k,uint64_t want){
    for(int hops=0;k&&hops<256;hops++){
        if(k==want) return 1;
        if(in_regions(k,40)) k=rd_mem(k+8,8);
        else if(p_class_getSuperclass_fn) k=(uint64_t)(uintptr_t)p_class_getSuperclass_fn((void*)(uintptr_t)k);
        else break;
    }
    return 0;
}
static tl_ismeta_fn p_class_isMetaClass_fn;
uint32_t tl_host_instance_size(uint64_t hostcls){
    return (hostcls&&p_class_getInstanceSize_fn)? (uint32_t)p_class_getInstanceSize_fn((void*)(uintptr_t)hostcls):8;
}
static int tl_recv_is_class(uint64_t recv){
    if(!p_class_isMetaClass_fn||!p_object_getClass_fn) return 0;
    void *c=p_object_getClass_fn((void*)(uintptr_t)recv);
    return c&&p_class_isMetaClass_fn(c);
}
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
    p_sel_getName_fn=(tl_selname_fn)dlsym(lo,"sel_getName");
    p_objc_getClass_fn=(tl_objclass_fn)dlsym(lo,"objc_getClass");
    p_class_addMethod_fn=(tl_addmeth_fn)dlsym(lo,"class_addMethod");
    p_class_addIvar_fn=(tl_addivar_fn)dlsym(lo,"class_addIvar");
    p_allocateClassPair_fn=(tl_allocpair_fn)dlsym(lo,"objc_allocateClassPair");
    p_registerClassPair_fn=(tl_regpair_fn)dlsym(lo,"objc_registerClassPair");
    p_class_createInstance_fn=(tl_createinst_fn)dlsym(lo,"class_createInstance");
    p_object_setIvar_fn=(tl_setivar_fn)dlsym(lo,"object_setIvar");
    p_object_getIvar_fn=(tl_getivar_fn)dlsym(lo,"object_getIvar");
    p_objc_msgSend_fn=(tl_msgsend_fn)dlsym(lo,"objc_msgSend");
    p_objc_msgSend_stret_fn=(tl_msgsend_fn)dlsym(lo,"objc_msgSend_stret");
    p_class_getInstanceSize_fn=(tl_getinstsize_fn)dlsym(lo,"class_getInstanceSize");
    p_class_isMetaClass_fn=(tl_ismeta_fn)dlsym(lo,"class_isMetaClass");
    p_class_getSuperclass_fn=(tl_getsuper_fn)dlsym(lo,"class_getSuperclass");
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

/* ---- guest-defined ObjC classes: registry + guest-native msgSend dispatch ---- */
typedef struct { char *name; uint64_t klass; } GuestClassReg;
static GuestClassReg g_gclasses[8192]; static int g_ngclasses=0;
void guest_class_register(uint64_t klass){
    if(!klass||g_ngclasses>=8192) return;
    uint64_t ro=rd_mem(klass+32,8);
    if(!ro||!in_regions(ro,32)) return;
    uint64_t np=rd_mem(ro+24,8);
    if(!np||!in_regions(np,1)) return;
    char buf[256]; int i=0;
    for(;i<250;i++){ char c=(char)rd_mem(np+i,1); buf[i]=c; if(!c) break; }
    buf[255]=0;
    if(i==0||i>=250) return;
    for(int j=0;j<g_ngclasses;j++) if(g_gclasses[j].klass==klass) return;
    g_gclasses[g_ngclasses].name=strdup(buf);
    g_gclasses[g_ngclasses].klass=klass;
    g_ngclasses++;
}
typedef struct { uint64_t cls, inst_ml, class_ml; } GuestCategory;
static GuestCategory g_gcats[4096]; static int g_ngcats=0;
void guest_category_register(uint64_t cat){
    if(!cat||g_ngcats>=4096||!in_regions(cat,40)) return;
    uint64_t cls=rd_mem(cat+8,8);
    if(!cls||!in_regions(cls,8)) return;
    uint64_t im=rd_mem(cat+16,8), cm=rd_mem(cat+24,8);
    for(int i=0;i<g_ngcats;i++) if(g_gcats[i].cls==cls&&g_gcats[i].inst_ml==im&&g_gcats[i].class_ml==cm) return;
    g_gcats[g_ngcats].cls=cls; g_gcats[g_ngcats].inst_ml=im; g_gcats[g_ngcats].class_ml=cm;
    g_ngcats++;
}
uint64_t guest_class_lookup(const char *name){
    for(int i=0;i<g_ngclasses;i++) if(!strcmp(g_gclasses[i].name,name)) return g_gclasses[i].klass;
    return 0;
}
static int guest_read_objc_str(uint64_t ptr,char *buf,size_t bufsz){
    if(!ptr||!in_regions(ptr,1)) return 0;
    size_t i=0;
    for(;i+1<bufsz;i++){ char c=(char)rd_mem(ptr+i,1); if(!c){ buf[i]=0; break; } if(c<32||c>126){ if(i==0) return 0; buf[i]=0; break; } buf[i]=c; }
    buf[bufsz-1]=0;
    return i>0;
}
/* name slot may point at a C string directly or at a sel_t { const char *name } */
static int guest_sel_matches(uint64_t slot,const char *want){
    char buf[512];
    if(guest_read_objc_str(slot,buf,sizeof(buf))&&!strcmp(buf,want)) return 1;
    if(in_regions(slot,8)){
        uint64_t v=rd_mem(slot,8);
        if(v&&v!=slot&&in_regions(v,1)&&guest_read_objc_str(v,buf,sizeof(buf))&&!strcmp(buf,want)) return 1;
    }
    return 0;
}
static void guest_read_cstr(uint64_t ptr,char *buf,size_t bufsz){
    buf[0]=0;
    if(!ptr||!in_regions(ptr,1)) return;
    size_t i=0;
    for(;i+1<bufsz;i++){ char c=(char)rd_mem(ptr+i,1); buf[i]=c; if(!c) break; }
    buf[bufsz-1]=0;
}
typedef struct { uint64_t imp; char types[256]; } GuestMethodInfo;
/* Walk kc chain (first node = start node: class for instance methods, metaclass for class methods).
   Returns 1 found, 0 not found (host_super_out = host superclass ptr where walk ended, if any). */
static int guest_scan_method_list(uint64_t ml,const char *selname,GuestMethodInfo *out){
    if(!ml||!in_regions(ml,8)) return 0;
    uint32_t w0=(uint32_t)rd_mem(ml,4), cnt=(uint32_t)rd_mem(ml+4,4);
    uint32_t entsize=w0&0xFFFF;
    int is_small=(w0>>16)&0x8000;
    if(cnt>=100000||(is_small&&entsize!=12)||(!is_small&&(entsize<24))) return 0;
    for(uint32_t i=0;i<cnt;i++){
        uint64_t e=ml+8+(uint64_t)i*(is_small?12:entsize);
        if(!in_regions(e,is_small?12:24)) break;
        uint64_t namep, imp=0, typesp=0;
        if(is_small){
            namep=e+(int64_t)(int32_t)rd_mem(e,4);
            typesp=(e+4)+(int64_t)(int32_t)rd_mem(e+4,4);
            imp=(e+8)+(int64_t)(int32_t)rd_mem(e+8,4);
        } else {
            namep=rd_mem(e,8); typesp=rd_mem(e+8,8); imp=rd_mem(e+16,8);
        }
        if(guest_sel_matches(namep,selname)){
            out->imp=imp;
            guest_read_cstr(typesp,out->types,sizeof(out->types));
            return 1;
        }
    }
    return 0;
}
/* Walk node chain. kc_class is the (non-meta) class corresponding to start_node for
   category matching; class_method!=0 when start_node is a metaclass. */
static int guest_lookup_method2(uint64_t start_node,uint64_t kc_class,int class_method,const char *selname,GuestMethodInfo *out,uint64_t *host_super_out){
    uint64_t k=start_node, kc=kc_class;
    for(int hops=0;k&&hops<64;hops++){
        if(!in_regions(k,40)){ if(host_super_out) *host_super_out=k; return 0; }
        uint64_t ro=rd_mem(k+32,8);
        if(ro&&in_regions(ro,64)){
            uint64_t ml=rd_mem(ro+32,8);
            if(guest_scan_method_list(ml,selname,out)) return 1;
        }
        for(int ci=0;ci<g_ngcats;ci++){
            uint64_t cml=0;
            if(class_method){ if(g_gcats[ci].cls==kc) cml=g_gcats[ci].class_ml; }
            else { if(g_gcats[ci].cls==k) cml=g_gcats[ci].inst_ml; }
            if(cml&&guest_scan_method_list(cml,selname,out)) return 1;
        }
        uint64_t sup=rd_mem(k+8,8);
        if(kc&&in_regions(kc,40)) kc=rd_mem(kc+8,8);
        k=sup;
    }
    return 0;
}
static int guest_lookup_method(uint64_t start,const char *selname,GuestMethodInfo *out,uint64_t *host_super_out){
    /* legacy wrapper: treat start as instance-method chain node */
    return guest_lookup_method2(start,start,0,selname,out,host_super_out);
}
static _Thread_local uint64_t tl_guestcall_sp_cursor=0;
static _Thread_local unsigned char *g_imp_stack=NULL;
static int guest_call_imp_regs(uint64_t imp,uint64_t recv,uint64_t *gp,unsigned __int128 *fp,unsigned char *stackbytes,int stacksz,uint64_t x8){
    if(!imp) return 0;
    if(!g_imp_stack){
        g_imp_stack=mmap(NULL,8*1024*1024,PROT_READ|PROT_WRITE,MAP_ANON|MAP_PRIVATE,-1,0);
        if(g_imp_stack==MAP_FAILED){ g_imp_stack=NULL; return 0; }
        add_region((uint64_t)(uintptr_t)g_imp_stack,(uint64_t)(uintptr_t)g_imp_stack+8*1024*1024);
    }
    Cpu saved; memcpy(&saved,&cpu,sizeof(cpu));
    uint64_t top=((uint64_t)(uintptr_t)g_imp_stack+8*1024*1024)&~15ULL;
    if(!tl_guestcall_sp_cursor) tl_guestcall_sp_cursor=top;
    uint64_t base=tl_guestcall_sp_cursor;
    uint64_t newsp=(base-512)&~15ULL;
    if(newsp<(uint64_t)(uintptr_t)g_imp_stack+1024*1024){ tl_guestcall_sp_cursor=top; newsp=(top-512)&~15ULL; }
    tl_guestcall_sp_cursor=newsp-128*1024;
    if(stackbytes&&stacksz>0){
        int cp=stacksz<512?stacksz:512;
        memcpy((void*)(uintptr_t)newsp,stackbytes,cp);
    }
    memset(&cpu,0,sizeof(cpu));
    for(int i=0;i<8;i++) cpu.x[i]=gp?gp[i]:0;
    cpu.x[0]=recv;
    if(fp) for(int i=0;i<8;i++){ cpu.v[i][0]=(uint64_t)fp[i]; cpu.v[i][1]=(uint64_t)(fp[i]>>64); }
    cpu.x[8]=x8;
    cpu.pc=imp; cpu.x[30]=0; cpu.sp=newsp;
    int rc=run_interp();
    uint64_t ox0=cpu.x[0], ox1=cpu.x[1];
    unsigned __int128 ov0=cpu.v[0][0]|((unsigned __int128)cpu.v[0][1]<<64);
    unsigned __int128 ov1=cpu.v[1][0]|((unsigned __int128)cpu.v[1][1]<<64);
    memcpy(&cpu,&saved,sizeof(cpu));
    tl_guestcall_sp_cursor=base;
    cpu.x[0]=ox0; cpu.x[1]=ox1;
    cpu.v[0][0]=(uint64_t)ov0; cpu.v[0][1]=(uint64_t)(ov0>>64);
    cpu.v[1][0]=(uint64_t)ov1; cpu.v[1][1]=(uint64_t)(ov1>>64);
    if(rc!=0&&getenv("TL_TRACE_DL")) fprintf(stderr,"tl-run: guest IMP %#llx rc=%d\n",(unsigned long long)imp,rc);
    cpu.pc=strip_pac(cpu.x[30]);
    return 1;
}
static int guest_call_imp(uint64_t imp,uint64_t recv){
    uint64_t gp[8]; unsigned __int128 fp[8];
    for(int i=0;i<8;i++){ gp[i]=cpu.x[i]; fp[i]=cpu.v[i][0]|((unsigned __int128)cpu.v[i][1]<<64); }
    gp[0]=recv;
    unsigned char stackbytes[512];
    memcpy(stackbytes,(void*)(uintptr_t)cpu.sp,512);
    return guest_call_imp_regs(imp,recv,gp,fp,stackbytes,512,cpu.x[8]);
}
/* ---- host proxy objects for guest instances handed to AppKit/host code ---- */
static void *tl_proxy_class=NULL;
static void *tl_proxy_ivar=NULL;
typedef void *(*tl_forwardImp_fn)(void*, void*, void*);
static void *tl_proxy_forwardInvocation(void *self, void *cmd, void *inv);
static void *tl_proxy_methodSignature(void *self, void *cmd, void *sel);
static long tl_proxy_conforms(void *self, void *cmd, void *proto);
static long tl_proxy_isKindOfClass(void *self, void *cmd, void *cls);
static void *tl_proxy_ensure_class(void);
static void *tl_proxy_ensure_class(void){
    if(tl_proxy_class) return tl_proxy_class;
    if(!objc_rt_init()) return NULL;
    void *nsobject=p_objc_getClass_fn("NSObject");
    if(!nsobject) return NULL;
    void *cls=p_allocateClassPair_fn(nsobject,"TlGuestProxy",0);
    if(!cls) return NULL;
    p_class_addIvar_fn(cls,"tl_guest",8,3,"@");
    /* find ivar handle by name for reliable get/set */
    {
        void *lo=dlopen("/usr/lib/libobjc.A.dylib",RTLD_NOW|RTLD_GLOBAL);
        if(lo){
            void *(*class_getInstanceVariable_fn)(void*,const char*)=(void*(*)(void*,const char*))dlsym(lo,"class_getInstanceVariable");
            if(class_getInstanceVariable_fn) tl_proxy_ivar=class_getInstanceVariable_fn(cls,"tl_guest");
        }
    }
    p_class_addMethod_fn(cls,p_sel_registerName_fn("forwardInvocation:"),(void*)tl_proxy_forwardInvocation,"v@:@");
    p_class_addMethod_fn(cls,p_sel_registerName_fn("methodSignatureForSelector:"),(void*)tl_proxy_methodSignature,"@@:@");
    p_class_addMethod_fn(cls,p_sel_registerName_fn("conformsToProtocol:"),(void*)tl_proxy_conforms,"B@:@");
    p_class_addMethod_fn(cls,p_sel_registerName_fn("isKindOfClass:"),(void*)tl_proxy_isKindOfClass,"B@:@");
    p_registerClassPair_fn(cls);
    tl_proxy_class=cls;
    return cls;
}
typedef struct { uint64_t guest; void *proxy; struct TlProxyEnt *next_dummy; } TlProxyEntDummy;
static struct { uint64_t guest; void *proxy; } tl_proxies[4096];
static int tl_nproxies=0;
static uint32_t tl_corrected_size(uint64_t klass);
extern void tl_imp_trampoline(void);
static int guest_collect_methods(uint64_t start_node,uint64_t kc_class,int class_method,char **out_sels,char **out_types,int maxout);
/* ---- mirror classes: host subclasses for guest classes with host superclasses ---- */
typedef struct { uint64_t gklass; void *mclass; } TlMirrorEnt;
static TlMirrorEnt tl_mirrors[1024]; static int tl_nmirrors=0;
static void *tl_mirror_class_for(uint64_t gklass);
static uint64_t tl_guest_klass_of_class(void *cls){
    for(int i=0;i<tl_nmirrors;i++) if((uint64_t)(uintptr_t)tl_mirrors[i].mclass==(uint64_t)(uintptr_t)cls) return tl_mirrors[i].gklass;
    return 0;
}
static void *tl_mirror_class_imp(void *self, void *cmd){
    (void)cmd;
    uint64_t gk=tl_guest_klass_of_class(p_object_getClass_fn(self));
    return (void*)(uintptr_t)(gk?gk:(uint64_t)(uintptr_t)p_object_getClass_fn(self));
}
static void *tl_mirror_superclass_imp(void *self, void *cmd){
    (void)cmd;
    uint64_t gk=tl_guest_klass_of_class(p_object_getClass_fn(self));
    if(!gk) return NULL;
    uint64_t sup=rd_mem(gk+8,8);
    if(sup&&in_regions(sup,8)){
        void *mc=tl_mirror_class_for(sup);
        return mc?mc:(void*)(uintptr_t)sup;
    }
    return (void*)(uintptr_t)sup;
}
uint64_t tl_mirror_guest_super(uint64_t gklass){
    uint64_t k=gklass;
    for(int hops=0;k&&hops<64;hops++){
        uint64_t sup=rd_mem(k+8,8);
        if(!sup) return 0;
        if(!in_regions(sup,8)) return sup; /* first host superclass */
        k=sup;
    }
    return 0;
}
static void *tl_mirror_class_for(uint64_t gklass){
    for(int i=0;i<tl_nmirrors;i++) if(tl_mirrors[i].gklass==gklass) return tl_mirrors[i].mclass;
    if(!objc_rt_init()||!p_allocateClassPair_fn) return NULL;
    uint64_t ro=rd_mem(gklass+32,8);
    if(!ro||!in_regions(ro,32)) return NULL;
    uint32_t gsz=(uint32_t)rd_mem(ro+8,4);
    uint64_t sup=rd_mem(gklass+8,8);
    void *super_cls=NULL;
    uint32_t super_sz=0;
    if(sup&&in_regions(sup,8)){
        super_cls=tl_mirror_class_for(sup);
        super_sz=tl_corrected_size(sup);
    } else {
        super_cls=sup?(void*)(uintptr_t)sup:p_objc_getClass_fn("NSObject");
        if(!super_cls) return NULL;
        super_sz=sup?tl_host_instance_size(sup):8;
    }
    if(!super_cls) return NULL;
    char nmbuf[256]; nmbuf[0]=0;
    guest_read_objc_str(rd_mem(ro+24,8),nmbuf,sizeof(nmbuf));
    char mname[300];
    if(nmbuf[0]&&!p_objc_getClass_fn(nmbuf)) snprintf(mname,sizeof(mname),"%s",nmbuf);
    else snprintf(mname,sizeof(mname),"%sTlM%llx",nmbuf[0]?nmbuf:"Guest",(unsigned long long)gklass);
    uint32_t want_sz=tl_corrected_size(gklass);
    unsigned long extra = want_sz>super_sz? (unsigned long)(want_sz-super_sz):0;
    void *cls=p_allocateClassPair_fn(super_cls,mname,0);
    if(!cls) return NULL;
    /* NOTE: modern libobjc ignores extraBytes in instanceSize allocation (verified
       empirically: usable size stayed 16 with extra=333). Reserve the guest ivar
       space with one dummy ivar instead, sized to the corrected guest layout. */
    if(extra>0) p_class_addIvar_fn(cls,"tl_space",(size_t)extra,3,"@");
    p_class_addMethod_fn(cls,p_sel_registerName_fn("forwardInvocation:"),(void*)tl_proxy_forwardInvocation,"v@:@");
    p_class_addMethod_fn(cls,p_sel_registerName_fn("methodSignatureForSelector:"),(void*)tl_proxy_methodSignature,"@@:@");
    p_class_addMethod_fn(cls,p_sel_registerName_fn("conformsToProtocol:"),(void*)tl_proxy_conforms,"B@:@");
    p_class_addMethod_fn(cls,p_sel_registerName_fn("isKindOfClass:"),(void*)tl_proxy_isKindOfClass,"B@:@");
    p_class_addMethod_fn(cls,p_sel_registerName_fn("superclass"),(void*)tl_mirror_superclass_imp,"@@:");
    {
        /* register a trampoline IMP for every guest method (instance + class sides) */
        static const char *skip_sels[]={"forwardInvocation:","methodSignatureForSelector:","conformsToProtocol:","isKindOfClass:","superclass",NULL};
        char **sels[2]; char **typs[2]; int counts[2]={0,0};
        for(int side=0;side<2;side++){
            sels[side]=calloc(1024,sizeof(char*)); typs[side]=calloc(1024,sizeof(char*));
            uint64_t start_node = side==0? gklass : rd_mem(gklass,8);
            counts[side]=guest_collect_methods(start_node,gklass,side,sels[side],typs[side],1024);
        }
        void *meta=p_object_getClass_fn(cls);
        for(int side=0;side<2;side++){
            void *target = side==0? cls : meta;
            if(!target) continue;
            for(int i=0;i<counts[side];i++){
                int skip=0;
                for(int j=0;skip_sels[j];j++) if(!strcmp(sels[side][i],skip_sels[j])) skip=1;
                if(skip) continue;
                p_class_addMethod_fn(target,p_sel_registerName_fn(sels[side][i]),(void*)tl_imp_trampoline,typs[side][i]);
            }
        }
        for(int side=0;side<2;side++){ for(int i=0;i<counts[side];i++){ free(sels[side][i]); free(typs[side][i]); } free(sels[side]); free(typs[side]); }
    }
    p_registerClassPair_fn(cls);
    if(tl_nmirrors<1024){ tl_mirrors[tl_nmirrors].gklass=gklass; tl_mirrors[tl_nmirrors].mclass=cls; tl_nmirrors++; }
    if(getenv("TL_TRACE_DL")){ const char *sn=""; if(p_objc_getClass_fn){ void *lo2=dlopen("/usr/lib/libobjc.A.dylib",RTLD_NOW|RTLD_GLOBAL); if(lo2){ const char*(*f)(void*)=(const char*(*)(void*))dlsym(lo2,"object_getClassName"); if(f) sn=f(super_cls); } } fprintf(stderr,"tl-run: mirror class for guest %#llx (%s) super=%p (%s) super_sz=%u want=%u extra=%lu\n",(unsigned long long)gklass,nmbuf,super_cls,sn,super_sz,want_sz,extra); }
    return cls;
}
/* Allocate an instance of a guest class: mirror (host object) if its chain reaches a
   host superclass, else plain calloc'd guest object. */
static uint64_t guest_alloc_instance(uint64_t gklass){
    uint64_t hs=tl_mirror_guest_super(gklass);
    if(hs){
        void *mc=tl_mirror_class_for(gklass);
        if(mc&&p_class_createInstance_fn){
            void *obj=p_class_createInstance_fn(mc,0);
            if(obj) return (uint64_t)(uintptr_t)obj;
        }
    }
    uint64_t ro=rd_mem(gklass+32,8);
    uint32_t isz=(ro&&in_regions(ro,32))?(uint32_t)rd_mem(ro+8,4):0;
    if(isz<8) isz=8;
    unsigned char *obj=calloc(1,isz);
    if(obj) *(uint64_t*)obj=gklass;
    return (uint64_t)(uintptr_t)obj;
}

/* ---- ivar layout delta: guest offsets assume a superclass size; mirrors use host sizes ---- */
static uint32_t tl_guest_ro_instance_size(uint64_t klass){
    uint64_t ro=rd_mem(klass+32,8);
    if(!ro||!in_regions(ro,32)) return 0;
    return (uint32_t)rd_mem(ro+8,4);
}
static uint32_t tl_guest_min_ivar_offset(uint64_t klass){
    uint64_t ro=rd_mem(klass+32,8);
    if(!ro||!in_regions(ro,64)) return 0xFFFFFFFFu;
    uint64_t ivars=rd_mem(ro+48,8);
    if(!ivars||!in_regions(ivars,8)) return 0xFFFFFFFFu;
    uint32_t entsize=(uint32_t)rd_mem(ivars,4), cnt=(uint32_t)rd_mem(ivars+4,4);
    if(!entsize||entsize<24||cnt>4096) return 0xFFFFFFFFu;
    uint32_t mn=0xFFFFFFFFu;
    for(uint32_t i=0;i<cnt;i++){
        uint64_t e=ivars+8+(uint64_t)i*entsize;
        if(!in_regions(e,24)) break;
        uint64_t slotp=rd_mem(e,8);
        if(!slotp||!in_regions(slotp,4)) continue;
        int64_t off=(int64_t)(int32_t)rd_mem(slotp,4);
        if(off>=0&&(uint32_t)off<mn) mn=(uint32_t)off;
    }
    return mn;
}
static int64_t tl_layout_delta(uint64_t klass,int depth){
    if(depth>32||!klass) return 0;
    uint64_t sup=rd_mem(klass+8,8);
    uint32_t assumed=tl_guest_min_ivar_offset(klass);
    int64_t super_corrected;
    if(sup&&in_regions(sup,8)){
        uint32_t gsup=tl_guest_ro_instance_size(sup);
        super_corrected=(int64_t)gsup+tl_layout_delta(sup,depth+1);
        if(assumed==0xFFFFFFFFu) assumed=gsup;
    } else {
        super_corrected=sup?(int64_t)tl_host_instance_size(sup):8;
        if(assumed==0xFFFFFFFFu) assumed=8;
    }
    return super_corrected-(int64_t)assumed;
}
static uint32_t tl_corrected_size(uint64_t klass){
    return tl_guest_ro_instance_size(klass)+(uint32_t)tl_layout_delta(klass,0);
}
void guest_patch_image_ivars(void){
    for(int ci=0;ci<g_ngclasses;ci++){
        uint64_t klass=g_gclasses[ci].klass;
        if(!tl_mirror_guest_super(klass)) continue;
        int64_t delta=tl_layout_delta(klass,0);
        if(!delta) continue;
        uint64_t ro=rd_mem(klass+32,8);
        if(!ro||!in_regions(ro,64)) continue;
        uint64_t ivars=rd_mem(ro+48,8);
        if(!ivars||!in_regions(ivars,8)) continue;
        uint32_t entsize=(uint32_t)rd_mem(ivars,4), cnt=(uint32_t)rd_mem(ivars+4,4);
        if(!entsize||entsize<24||cnt>4096) continue;
        for(uint32_t i=0;i<cnt;i++){
            uint64_t e=ivars+8+(uint64_t)i*entsize;
            if(!in_regions(e,24)) break;
            uint64_t slotp=rd_mem(e,8);
            if(!slotp||!in_regions(slotp,4)) continue;
            int32_t cur=(int32_t)rd_mem(slotp,4);
            int32_t nv=cur+(int32_t)delta;
            memcpy((void*)(uintptr_t)slotp,&nv,4);
            if(getenv("TL_TRACE_DL")) fprintf(stderr,"tl-run: ivarfix %s slot=%#llx %d -> %d\n",g_gclasses[ci].name,(unsigned long long)slotp,cur,nv);
        }
    }
}

static void *tl_proxy_for(uint64_t guestobj){
    for(int i=0;i<tl_nproxies;i++) if(tl_proxies[i].guest==guestobj) return tl_proxies[i].proxy;
    void *cls=tl_proxy_ensure_class();
    if(!cls||!p_class_createInstance_fn) return NULL;
    void *inst=p_class_createInstance_fn(cls,0);
    if(!inst) return NULL;
    if(tl_proxy_ivar&&p_object_setIvar_fn) p_object_setIvar_fn(inst,tl_proxy_ivar,(void*)(uintptr_t)guestobj);
    if(tl_nproxies<4096){ tl_proxies[tl_nproxies].guest=guestobj; tl_proxies[tl_nproxies].proxy=inst; tl_nproxies++; }
    return inst;
}
static int guest_safe_rd64(uint64_t a,uint64_t *out){
    if(sigsetjmp(g_fault_jb,1)) return 0;
    g_fault_armed=1; memcpy(out,(void*)(uintptr_t)a,8); g_fault_armed=0;
    return 1;
}
static int guest_obj_like(uint64_t v){
    if(v<0x100000000ULL) return 0;
    if(!in_regions(v,8)&&!(v>=0x600000000000ULL&&v<0x800000000000ULL)) return 0; /* host malloc/objc heap zones only; FP bit-patterns in GP slots excluded */
    uint64_t isa;
    if(!guest_safe_rd64(v,&isa)) return 0;
    if(!isa||!in_regions(isa,1)) return 0;
    /* exclude guest class structs themselves */
    uint64_t ro=0;
    if(guest_safe_rd64(v+32,&ro)&&ro&&in_regions(ro,32)){
        uint64_t np=0;
        if(guest_safe_rd64(ro+24,&np)&&np&&in_regions(np,1)){
            char nm[64];
            if(guest_read_objc_str(np,nm,sizeof(nm))) return 0;
        }
    }
    return 1;
}

/* ---- proxy IMPs (host side; called by host runtime via forwarding) ---- */
static void *host_msg_id(void *o, void *sel){ typedef void *(*F)(void*,void*); return ((F)p_objc_msgSend_fn)(o,sel); }
static long host_msg_long(void *o, void *sel){ typedef long (*F)(void*,void*); return ((F)p_objc_msgSend_fn)(o,sel); }
static const char *host_msg_cstr(void *o, void *sel){ typedef const char *(*F)(void*,void*); return ((F)p_objc_msgSend_fn)(o,sel); }
static uint64_t tl_proxy_guest_obj(void *self){
    if(!tl_proxy_ivar||!p_object_getIvar_fn) return 0;
    return (uint64_t)(uintptr_t)p_object_getIvar_fn(self,tl_proxy_ivar);
}
static uint64_t tl_resolve_guest_for_proxy(void *self,uint64_t *out_klass){
    void *cls=p_object_getClass_fn?p_object_getClass_fn(self):NULL;
    uint64_t gk=cls?tl_guest_klass_of_class(cls):0;
    if(gk){ *out_klass=gk; return (uint64_t)(uintptr_t)self; }
    uint64_t guest=tl_proxy_guest_obj(self);
    *out_klass=guest?rd_mem(guest,8):0;
    return guest;
}
static void *tl_proxy_methodSignature(void *self, void *cmd, void *sel){
    (void)cmd;
    uint64_t klass=0; uint64_t guest=tl_resolve_guest_for_proxy(self,&klass);
    if(!guest||!p_sel_getName_fn) return NULL;
    const char *selname=p_sel_getName_fn(sel);
    if(!selname) return NULL;
    GuestMethodInfo mi; uint64_t hs=0;
    if(!guest_lookup_method2(klass,klass,0,selname,&mi,&hs)||!mi.imp) return NULL;
    void *sigCls=p_objc_getClass_fn("NSMethodSignature");
    if(!sigCls) return NULL;
    typedef void *(*F)(void*,void*,const char*);
    return ((F)p_objc_msgSend_fn)(sigCls,p_sel_registerName_fn("signatureWithObjCTypes:"),mi.types);
}
static long tl_proxy_conforms(void *self, void *cmd, void *proto){ (void)self;(void)cmd;(void)proto; return 1; }
static long tl_proxy_isKindOfClass(void *self, void *cmd, void *cls){
    (void)cmd;
    uint64_t k=0; uint64_t guest=tl_resolve_guest_for_proxy(self,&k);
    if(!guest) return 0;
    uint64_t want=(uint64_t)(uintptr_t)cls;
    return tl_class_is_kind(k,want);
}
static void *tl_proxy_forwardInvocation(void *self, void *cmd, void *inv){
    (void)cmd;
    uint64_t klass=0; uint64_t guest=tl_resolve_guest_for_proxy(self,&klass);
    if(!guest||!p_sel_getName_fn) return NULL;
    void *sel=host_msg_id(inv,p_sel_registerName_fn("selector"));
    const char *selname=p_sel_getName_fn(sel);
    if(!selname) return NULL;
    GuestMethodInfo mi; uint64_t hs=0;
    if(!guest_lookup_method2(klass,klass,0,selname,&mi,&hs)||!mi.imp){
        if(getenv("TL_TRACE_DL")) fprintf(stderr,"tl-run: proxy forward %s: no guest IMP\n",selname);
        return NULL;
    }
    /* parse guest types: ret, self, cmd, args... */
    const char *p=objc_skip_quals(mi.types);
    const char *rend=objc_type_end(p);
    char retcopy[256]; size_t rl=(size_t)(rend-p); if(rl>=sizeof(retcopy)) rl=sizeof(retcopy)-1;
    memcpy(retcopy,p,rl); retcopy[rl]=0;
    p=rend;
    for(int k=0;k<2;k++){ p=objc_skip_digits(objc_skip_quals(p)); if(!*p) break; p=objc_type_end(p); }
    void *sig=host_msg_id(inv,p_sel_registerName_fn("methodSignature"));
    long nargs=host_msg_long(sig,p_sel_registerName_fn("numberOfArguments"));
    uint64_t gp[8]={0}; unsigned __int128 fp[8]={0};
    unsigned char stackbytes[512]={0}; int nsb=0;
    gp[0]=guest; gp[1]=(uint64_t)(uintptr_t)sel;
    int gpidx=2, fpidx=0;
    typedef void (*Fget)(void*,void*,void*,long);
    Fget getArg=(Fget)p_objc_msgSend_fn;
    int argi=2;
    while(*p&&argi<nargs){
        p=objc_skip_digits(objc_skip_quals(p));
        if(!*p||*p=='.') break;
        ObjCType ti; objc_classify(p,&ti);
        const char *tend=objc_type_end(p);
        unsigned char abuf[512]; memset(abuf,0,sizeof(abuf));
        getArg(inv,p_sel_registerName_fn("getArgument:atIndex:"),abuf,argi);
        if(ti.is_struct&&ti.is_fp_hfa){
            int pieces = ti.all_float&&!ti.all_double? (int)((ti.size+15)/16) : ti.fp_leaves;
            if(fpidx+pieces<=8){
                if(ti.all_float&&!ti.all_double){ for(int k2=0;k2<pieces;k2++) memcpy(&fp[fpidx++],abuf+k2*16,16); }
                else { for(int k2=0;k2<ti.fp_leaves;k2++){ uint64_t v; memcpy(&v,abuf+k2*8,8); fp[fpidx++]=v; } }
            } else { int cp=ti.size<512?(int)ti.size:512; if(nsb+cp<=512){ memcpy(stackbytes+nsb,abuf,cp); nsb+=(cp+7)&~7; } }
        } else if(!ti.is_struct&&ti.scalar_fp){
            uint64_t v; memcpy(&v,abuf,8);
            if(fpidx<8) fp[fpidx++]=v;
            else if(nsb+8<=512){ memcpy(stackbytes+nsb,&v,8); nsb+=8; }
        } else if(ti.is_struct&&ti.size>16){
            /* Darwin arm64: large structs by invisible reference */
            unsigned char *cp=malloc(ti.size<512?ti.size:512);
            if(cp){ memcpy(cp,abuf,ti.size<512?ti.size:512); }
            uint64_t v=(uint64_t)(uintptr_t)cp;
            if(gpidx<8) gp[gpidx++]=v;
            else if(nsb+8<=512){ memcpy(stackbytes+nsb,&v,8); nsb+=8; }
        } else if(ti.is_struct){
            int slots=(int)((ti.size+7)/8);
            for(int s2=0;s2<slots;s2++){
                uint64_t v; memcpy(&v,abuf+s2*8,8);
                if(gpidx<8) gp[gpidx++]=v;
                else if(nsb+8<=512){ memcpy(stackbytes+nsb,&v,8); nsb+=8; }
            }
        } else {
            uint64_t v; memcpy(&v,abuf,8);
            if(gpidx<8) gp[gpidx++]=v;
            else if(nsb+8<=512){ memcpy(stackbytes+nsb,&v,8); nsb+=8; }
        }
        argi++;
        p=tend;
    }
    ObjCType rti; objc_classify(retcopy,&rti);
    unsigned long rsz=0; p_sizealign_fn(retcopy,&rsz,NULL);
    const char *rc=objc_skip_quals(retcopy);
    unsigned char *sretbuf=NULL;
    uint64_t x8=0;
    if(rti.is_struct&&!rti.is_fp_hfa&&rsz>16){ sretbuf=calloc(1,512); x8=(uint64_t)(uintptr_t)sretbuf; }
    guest_call_imp_regs(mi.imp,guest,gp,fp,stackbytes,nsb,x8);
    if(rc[0]!='v'&&sig){
        unsigned char rbuf[512]; memset(rbuf,0,sizeof(rbuf));
        if(rti.is_struct&&rti.is_fp_hfa&&rsz<=16){
            if(rti.all_float&&!rti.all_double){ memcpy(rbuf,&cpu.v[0][0],16); }
            else { for(int k2=0;k2<rti.fp_leaves&&k2<2;k2++){ uint64_t v=cpu.v[k2][0]; memcpy(rbuf+k2*8,&v,8); } }
        } else if(rti.is_struct&&rsz>16){
            if(sretbuf) memcpy(rbuf,sretbuf,rsz<512?rsz:512);
        } else if(rti.is_struct){
            memcpy(rbuf,&cpu.x[0],8); if(rsz>8) memcpy(rbuf+8,&cpu.x[1],8);
        } else if(!rti.is_struct&&rc[0]=='f'){
            memcpy(rbuf,cpu.v[0],4);
        } else if(!rti.is_struct&&rc[0]=='d'){
            memcpy(rbuf,cpu.v[0],8);
        } else {
            memcpy(rbuf,&cpu.x[0],8);
        }
        typedef void (*Fset)(void*,void*,void*);
        ((Fset)p_objc_msgSend_fn)(inv,p_sel_registerName_fn("setReturnValue:"),rbuf);
    }
    if(sretbuf) free(sretbuf);
    if(getenv("TL_TRACE_DL")) fprintf(stderr,"tl-run: proxy forward %s -> guest IMP %#llx done\n",selname,(unsigned long long)mi.imp);
    return NULL;
}


/* ---- mirror trampoline: one native IMP for all guest methods on mirror classes ---- */
typedef struct { uint64_t gp[6]; unsigned __int128 fp[8]; uint64_t *stack_args; uint64_t al; } TlImpCtx;
extern void tl_imp_trampoline(void);
static int guest_collect_methods(uint64_t start_node,uint64_t kc_class,int class_method,
                                 char **out_sels,char **out_types,int maxout){
    int n=0;
    uint64_t k=start_node, kc=kc_class;
    for(int hops=0;k&&hops<64&&n<maxout;hops++){
        if(!in_regions(k,40)) break;
        uint64_t ro=rd_mem(k+32,8);
        /* gather lists: base list + category lists for this node */
        uint64_t lists[40]; int nl=0;
        if(ro&&in_regions(ro,64)&&rd_mem(ro+32,8)) lists[nl++]=rd_mem(ro+32,8);
        for(int ci=0;ci<g_ngcats&&nl<40;ci++){
            uint64_t cml=0;
            if(class_method){ if(g_gcats[ci].cls==kc) cml=g_gcats[ci].class_ml; }
            else if(g_gcats[ci].cls==k) cml=g_gcats[ci].inst_ml;
            if(cml) lists[nl++]=cml;
        }
        for(int li=0;li<nl&&n<maxout;li++){
            uint64_t ml=lists[li];
            if(!ml||!in_regions(ml,8)) continue;
            uint32_t w0=(uint32_t)rd_mem(ml,4), cnt=(uint32_t)rd_mem(ml+4,4);
            uint32_t entsize=w0&0xFFFF; int is_small=(w0>>16)&0x8000;
            if(cnt>=100000||(is_small&&entsize!=12)||(!is_small&&entsize<24)) continue;
            for(uint32_t i=0;i<cnt&&n<maxout;i++){
                uint64_t e=ml+8+(uint64_t)i*(is_small?12:entsize);
                if(!in_regions(e,is_small?12:24)) break;
                uint64_t namep, typesp=0;
                if(is_small){ namep=e+(int64_t)(int32_t)rd_mem(e,4); typesp=(e+4)+(int64_t)(int32_t)rd_mem(e+4,4); }
                else { namep=rd_mem(e,8); typesp=rd_mem(e+8,8); }
                char selbuf2[512];
                /* resolve name slot to string (direct or sel_t deref) */
                int ok=0;
                if(guest_read_objc_str(namep,selbuf2,sizeof(selbuf2))) ok=1;
                else if(in_regions(namep,8)){
                    uint64_t v=rd_mem(namep,8);
                    if(v&&v!=namep&&in_regions(v,1)&&guest_read_objc_str(v,selbuf2,sizeof(selbuf2))) ok=1;
                }
                if(!ok||!selbuf2[0]) continue;
                int dup=0;
                for(int j=0;j<n;j++) if(!strcmp(out_sels[j],selbuf2)){ dup=1; break; }
                if(dup) continue;
                char tbuf[256]; guest_read_cstr(typesp,tbuf,sizeof(tbuf));
                out_sels[n]=strdup(selbuf2);
                out_types[n]=strdup(tbuf[0]?tbuf:"v@:");
                n++;
            }
        }
        uint64_t sup=rd_mem(k+8,8);
        if(kc&&in_regions(kc,40)) kc=rd_mem(kc+8,8);
        k=sup;
    }
    return n;
}
static uint64_t tl_trampoline_resolve_self(uint64_t self,uint64_t *out_klass,int *out_is_class){
    uint64_t asclass=tl_guest_klass_of_class((void*)(uintptr_t)self);
    if(asclass){ *out_klass=asclass; *out_is_class=1; return asclass; }
    void *cls=p_object_getClass_fn?(void*)p_object_getClass_fn((void*)(uintptr_t)self):NULL;
    uint64_t gk=cls?tl_guest_klass_of_class(cls):0;
    if(gk){ *out_klass=gk; *out_is_class=0; return self; }
    uint64_t guest=tl_proxy_guest_obj((void*)(uintptr_t)self);
    *out_klass=guest?rd_mem(guest,8):0;
    *out_is_class=0;
    return guest;
}
static int tl_selname_ok(const char *s){
    if(!s) return 0;
    for(int i=0;i<200;i++){ unsigned char c=(unsigned char)s[i]; if(!c) return i>0; if(c<32||c>126) return 0; }
    return 0;
}
static int tl_try_trampoline_interp(uint64_t self_in,uint64_t cmd,int *out_is_class,uint64_t *out_guest,uint64_t *out_klass,GuestMethodInfo *out_mi){
    if(!cmd||!p_sel_getName_fn) return 0;
    const char *selname=p_sel_getName_fn((void*)(uintptr_t)cmd);
    if(!tl_selname_ok(selname)) return 0;
    uint64_t klass=0; int is_class=0;
    uint64_t guest=tl_trampoline_resolve_self(self_in,&klass,&is_class);
    if(!guest||!klass) return 0;
    uint64_t start_node=is_class? rd_mem(klass,8) : klass;
    uint64_t hs=0;
    if(!guest_lookup_method2(start_node,klass,is_class,selname,out_mi,&hs)) return 0;
    *out_is_class=is_class; *out_guest=guest; *out_klass=klass;
    return 1;
}
static int tl_ret_is_sysv_sret(const char *types){
    if(!types) return 0;
    const char *rp=objc_skip_quals(types);
    ObjCType rti; objc_classify(rp,&rti);
    return rti.is_struct&&(rti.size>16||(!rti.is_fp_hfa&&rti.fp_leaves>0));
}
void tl_trampoline_handler(TlImpCtx *ctx){
    GuestMethodInfo mi; int is_class=0; uint64_t guest=0, klass=0;
    int sysv_sret=0, found=0;
    const char *selname=NULL;
    /* Interpretation A (no sret): self=gp[0], _cmd=gp[1] */
    if(tl_try_trampoline_interp(ctx->gp[0],ctx->gp[1],&is_class,&guest,&klass,&mi)){
        if(!tl_ret_is_sysv_sret(mi.types)){ found=1; selname=p_sel_getName_fn((void*)(uintptr_t)ctx->gp[1]); }
    }
    if(!found){
        /* Interpretation B (sret): sret=gp[0], self=gp[1], _cmd=gp[2] */
        GuestMethodInfo mi2; int ic2=0; uint64_t g2=0,k2=0;
        if(tl_try_trampoline_interp(ctx->gp[1],ctx->gp[2],&ic2,&g2,&k2,&mi2)&&tl_ret_is_sysv_sret(mi2.types)){
            found=1; sysv_sret=1; is_class=ic2; guest=g2; klass=k2; mi=mi2;
            selname=p_sel_getName_fn((void*)(uintptr_t)ctx->gp[2]);
        }
    }
    if(!found){
        if(getenv("TL_TRACE_DL")) fprintf(stderr,"tl-run: trampoline: no guest IMP for cmd gp1/gp2\n");
        ctx->gp[0]=0; ctx->gp[1]=0; ctx->fp[0]=0; return;
    }
    uint64_t sretptr=sysv_sret?ctx->gp[0]:0;
    /* parse types: ret, self, cmd, args */
    const char *p=objc_skip_quals(mi.types);
    const char *rend=objc_type_end(p);
    char retcopy[256]; size_t rl=(size_t)(rend-p); if(rl>=sizeof(retcopy)) rl=sizeof(retcopy)-1;
    memcpy(retcopy,p,rl); retcopy[rl]=0;
    p=rend;
    for(int kk=0;kk<2;kk++){ p=objc_skip_digits(objc_skip_quals(p)); if(!*p) break; p=objc_type_end(p); }
    ObjCType rti; objc_classify(retcopy,&rti);
    int guest_sret = rti.is_struct&&!rti.is_fp_hfa&&rti.size>16;
    uint64_t gp[8]={0}; unsigned __int128 fp[8]={0};
    unsigned char stackbytes[512]={0}; int nsb=0;
    gp[0]=guest; gp[1]=ctx->gp[sysv_sret?2:1];
    int gp_src=sysv_sret?3:2, fp_src=0, stk_src=0, gpidx=2, fpidx=0, varargs=0;
    unsigned char *sretbuf=NULL;
    uint64_t x8=0;
    if(guest_sret){
        if(sysv_sret&&sretptr) x8=sretptr;
        else { sretbuf=calloc(1,512); x8=(uint64_t)(uintptr_t)sretbuf; }
    }
    while(*p){
        p=objc_skip_digits(objc_skip_quals(p));
        if(!*p) break;
        if(*p=='.'){ varargs=1; break; }
        ObjCType ti; objc_classify(p,&ti);
        const char *tend=objc_type_end(p);
        if(ti.is_struct&&ti.is_fp_hfa&&ti.fp_leaves<=4){
            unsigned char srcb[512]; memset(srcb,0,sizeof(srcb));
            int cpsz=ti.size<512?(int)ti.size:512;
            if(ti.size<=32){
                int slots=(int)((ti.size+15)/16);
                for(int s2=0;s2<slots;s2++){ if(fp_src<8){ memcpy(srcb+s2*16,&ctx->fp[fp_src++],16); } }
            } else {
                for(int s2=0;s2<2&&fp_src<8;s2++) memcpy(srcb+s2*16,&ctx->fp[fp_src++],16);
                int rem=cpsz-32;
                if(rem>0){ memcpy(srcb+32,(unsigned char*)(ctx->stack_args+stk_src),rem); stk_src+=(rem+7)/8; }
            }
            if(fpidx+ti.fp_leaves<=8){
                if(ti.all_float&&!ti.all_double){
                    for(int li=0;li<ti.fp_leaves;li++){ uint32_t fv; memcpy(&fv,srcb+li*4,4); fp[fpidx++]=fv; }
                } else {
                    for(int li=0;li<ti.fp_leaves;li++){ uint64_t dv; memcpy(&dv,srcb+li*8,8); fp[fpidx++]=dv; }
                }
            } else {
                if(nsb+cpsz<=512){ memcpy(stackbytes+nsb,srcb,cpsz); nsb+=(cpsz+7)&~7; }
            }
        } else if(!ti.is_struct&&ti.scalar_fp){
            uint64_t v=0; if(fp_src<8){ memcpy(&v,&ctx->fp[fp_src++],8); }
            if(fpidx<8) fp[fpidx++]=v;
            else if(nsb+8<=512){ memcpy(stackbytes+nsb,&v,8); nsb+=8; }
        } else if(ti.is_struct&&ti.size<=16){
            int slots=(int)((ti.size+7)/8);
            for(int s2=0;s2<slots;s2++){
                uint64_t v= gp_src<6? ctx->gp[gp_src++] : ctx->stack_args[stk_src++];
                if(gpidx<8) gp[gpidx++]=v;
                else if(nsb+8<=512){ memcpy(stackbytes+nsb,&v,8); nsb+=8; }
            }
        } else {
            /* GP scalar or struct-by-reference (both sides pass a value/pointer in a GP slot) */
            uint64_t v= gp_src<6? ctx->gp[gp_src++] : ctx->stack_args[stk_src++];
            if(gpidx<8) gp[gpidx++]=v;
            else if(nsb+8<=512){ memcpy(stackbytes+nsb,&v,8); nsb+=8; }
        }
        p=tend;
    }
    if(varargs){
        while(gp_src<6&&gpidx<8) gp[gpidx++]=ctx->gp[gp_src++];
        while(fp_src<8&&fpidx<8) fp[fpidx++]=ctx->fp[fp_src++];
        while(gpidx<8&&stk_src<64){ /* remaining stack slots -> guest regs then stack */
            if(nsb+8>512) break;
            memcpy(stackbytes+nsb,&ctx->stack_args[stk_src++],8); nsb+=8;
        }
    }
    guest_call_imp_regs(mi.imp,guest,gp,fp,stackbytes,nsb,x8);
    if(sysv_sret&&sretptr){
        if(rti.is_struct&&rti.is_fp_hfa){
            unsigned char packed[64]; memset(packed,0,sizeof(packed));
            if(rti.all_float&&!rti.all_double){
                for(int li=0;li<rti.fp_leaves&&li<4;li++){ uint32_t fv=(uint32_t)cpu.v[li][0]; memcpy(packed+li*4,&fv,4); }
            } else {
                for(int li=0;li<rti.fp_leaves&&li<4;li++){ uint64_t dv=cpu.v[li][0]; memcpy(packed+li*8,&dv,8); }
            }
            memcpy((void*)(uintptr_t)sretptr,packed,rti.size<64?rti.size:64);
        } else if(rti.is_struct&&rti.size<=16){
            memcpy((void*)(uintptr_t)sretptr,&cpu.x[0],8);
            if(rti.size>8) memcpy((void*)(uintptr_t)sretptr+8,&cpu.x[1],8);
        }
        ctx->gp[0]=sretptr; ctx->gp[1]=0; ctx->fp[0]=0;
    } else if(guest_sret&&sretbuf){
        /* SysV register return for large struct is impossible (caller used plain msgSend):
           bytes are in sretbuf; nothing sensible to return in regs. */
        ctx->gp[0]=x8; ctx->gp[1]=0; ctx->fp[0]=0;
    } else {
        ctx->gp[0]=cpu.x[0]; ctx->gp[1]=cpu.x[1];
        if(rti.is_struct&&rti.is_fp_hfa){
            unsigned __int128 out=0;
            if(rti.all_float&&!rti.all_double){
                unsigned char packed[16]={0};
                for(int li=0;li<rti.fp_leaves&&li<4;li++){ uint32_t fv=(uint32_t)cpu.v[li][0]; memcpy(packed+li*4,&fv,4); }
                memcpy(&out,packed,16);
            } else {
                for(int li=0;li<rti.fp_leaves&&li<2;li++){ uint64_t dv=cpu.v[li][0]; memcpy((unsigned char*)&out+li*8,&dv,8); }
            }
            ctx->fp[0]=out;
        } else {
            ctx->fp[0]=cpu.v[0][0]|((unsigned __int128)cpu.v[0][1]<<64);
        }
    }
    if(sretbuf) free(sretbuf);
    if(getenv("TL_TRACE_DL")) fprintf(stderr,"tl-run: trampoline %s -> guest IMP %#llx done\n",selname,(unsigned long long)mi.imp);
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
    void *guest_host_meth=NULL;
    uint64_t isa=rd_mem(recv,8);
    if(g_trace_imports) fprintf(stderr,"tl-run: msgSendEnter sel=%s recv=%#llx isa=%#llx super=%d\n",selbuf,(unsigned long long)recv,(unsigned long long)isa,is_super);
    if(in_regions(isa,1)){
        /* guest-defined receiver: guest-native dispatch */
        uint64_t recv_ro = in_regions(recv,64)? rd_mem(recv+32,8) : 0;
        int recv_is_class = 0;
        if(recv_ro&&in_regions(recv_ro,64)){
            char nmbuf[256];
            if(guest_read_objc_str(rd_mem(recv_ro+24,8),nmbuf,sizeof(nmbuf))) recv_is_class=1;
        }
        uint64_t klass = recv_is_class? recv : isa;
        uint64_t start_node;
        if(is_super){
            uint64_t sup=rd_mem(cpu.x[0]+8,8);
            start_node = recv_is_class? (in_regions(sup,8)? rd_mem(sup,8):sup) : sup;
            if(in_regions(start_node,8)&&rd_mem(start_node,8)) klass=start_node;
        } else start_node = recv_is_class? isa : klass;
        if(g_trace_imports) fprintf(stderr,"tl-run: guest msgSend sel=%s recv=%#llx class=%d klass=%#llx start=%#llx\n",selbuf,(unsigned long long)recv,recv_is_class,(unsigned long long)klass,(unsigned long long)start_node);
        /* alloc/new on a guest class */
        if(recv_is_class&&(!strcmp(selbuf,"alloc")||!strcmp(selbuf,"new"))){
            uint64_t ro=rd_mem(recv+32,8);
            (void)ro;
            unsigned char *obj=(unsigned char*)(uintptr_t)guest_alloc_instance(recv);
            if(g_trace_imports) fprintf(stderr,"tl-run: guest %s %s -> obj=%p isz=%u\n",selbuf,recv_is_class?"":"", (void*)obj,0);
            if(obj&&!strcmp(selbuf,"new")){
                GuestMethodInfo mi; uint64_t hsup=0;
                if(guest_lookup_method2(klass,klass,0,"init",&mi,&hsup)&&mi.imp){
                    cpu.x[0]=(uint64_t)(uintptr_t)obj;
                    guest_call_imp(mi.imp,(uint64_t)(uintptr_t)obj);
                    return true;
                }
            }
            cpu.x[0]=(uint64_t)(uintptr_t)obj; cpu.pc=strip_pac(cpu.x[30]); return true;
        }
        GuestMethodInfo mi; uint64_t host_super=0;
        if(guest_lookup_method2(start_node,klass,recv_is_class,selbuf,&mi,&host_super)&&mi.imp){
            guest_call_imp(mi.imp,recv);
            return true;
        }
        /* NSObject-ish fallbacks (guest lookup found nothing) */
        if(!strcmp(selbuf,"retain")||!strcmp(selbuf,"autorelease")||!strcmp(selbuf,"copy")||!strcmp(selbuf,"mutableCopy")||!strcmp(selbuf,"self")){
            cpu.x[0]=recv; cpu.pc=strip_pac(cpu.x[30]); return true;
        }
        if(!strcmp(selbuf,"release")){ cpu.x[0]=0; cpu.pc=strip_pac(cpu.x[30]); return true; }
        if(!strcmp(selbuf,"retainCount")){ cpu.x[0]=1; cpu.pc=strip_pac(cpu.x[30]); return true; }
        if(!strcmp(selbuf,"hash")){ cpu.x[0]=recv>>4; cpu.pc=strip_pac(cpu.x[30]); return true; }
        if(!strcmp(selbuf,"isEqual")){ cpu.x[0]=(cpu.x[2]==recv)?1:0; cpu.pc=strip_pac(cpu.x[30]); return true; }
        if(!strcmp(selbuf,"class")){ cpu.x[0]=klass; cpu.pc=strip_pac(cpu.x[30]); return true; }
        if(!strcmp(selbuf,"respondsToSelector")){
            char abuf[512];
            uint64_t ap=cpu.x[2];
            const char *an=ap&&in_regions(ap,1)? (const char*)(uintptr_t)ap:0;
            /* cpu.x[2] is a SEL: read its name string (selguest-style) or sel_t */
            int found=0;
            if(an){
                char nb[512]; nb[0]=0;
                /* try direct string at ap, else sel_t deref */
                if(guest_read_objc_str(ap,nb,sizeof(nb))){}
                else if(in_regions(ap,8)&&guest_read_objc_str(rd_mem(ap,8),nb,sizeof(nb))){}
                if(nb[0]){ GuestMethodInfo tmi; uint64_t hs=0; found=guest_lookup_method2(start_node,klass,recv_is_class,nb,&tmi,&hs); (void)abuf; }
            }
            cpu.x[0]=found?1:0; cpu.pc=strip_pac(cpu.x[30]); return true;
        }
        if(!strcmp(selbuf,"isKindOfClass")){
            cpu.x[0]=tl_class_is_kind(klass,cpu.x[2])?1:0; cpu.pc=strip_pac(cpu.x[30]); return true;
        }
        if(host_super){
            void *hmeth=p_getinst_fn((void*)host_super,hsel);
            if(!hmeth) hmeth=p_getcls_fn((void*)host_super,hsel);
            if(hmeth){
                if(g_trace_imports) fprintf(stderr,"tl-run: guest msgSend sel=%s -> host superclass IMP %p (recv guest obj)\n",selbuf,hmeth);
                guest_host_meth=hmeth;
                goto host_dispatch;
            }
        }
        if(!strcmp(selbuf,"init")){ cpu.x[0]=recv; cpu.pc=strip_pac(cpu.x[30]); return true; }
        if(g_trace_imports) fprintf(stderr,"tl-run: guest msgSend sel=%s no guest IMP (host_super=%#llx) -> nil\n",selbuf,(unsigned long long)host_super);
        if(getenv("TL_DUMP_METHODS")){
            uint64_t k=start_node;
            for(int hops=0;k&&hops<4&&in_regions(k,40);hops++){
                uint64_t ro=rd_mem(k+32,8);
                fprintf(stderr,"tl-run: DUMP node=%#llx ro=%#llx\n",(unsigned long long)k,(unsigned long long)ro);
                if(ro&&in_regions(ro,64)){
                    uint64_t ml=rd_mem(ro+32,8);
                    if(ml&&in_regions(ml,8)){
                        uint32_t w0=(uint32_t)rd_mem(ml,4), cnt=(uint32_t)rd_mem(ml+4,4);
                        int is_small=(w0>>16)&0x8000; uint32_t es=w0&0xFFFF;
                        fprintf(stderr,"tl-run: DUMP ml=%#llx w0=%08x cnt=%u small=%d es=%u\n",(unsigned long long)ml,w0,cnt,is_small,es);
                        for(uint32_t i=0;i<cnt&&i<40;i++){
                            uint64_t e=ml+8+(uint64_t)i*(is_small?12:es);
                            uint64_t namep=is_small? e+(int64_t)(int32_t)rd_mem(e,4) : rd_mem(e,8);
                            char b1[128],b2[128]; b1[0]=b2[0]=0;
                            guest_read_objc_str(namep,b1,sizeof(b1));
                            if(in_regions(namep,8)) guest_read_objc_str(rd_mem(namep,8),b2,sizeof(b2));
                            fprintf(stderr,"tl-run: DUMP  [%u] namep=%#llx direct=%s deref=%s\n",i,(unsigned long long)namep,b1,b2);
                        }
                    }
                }
                k=rd_mem(k+8,8);
            }
            fprintf(stderr,"tl-run: DUMP ngcats=%d\n",g_ngcats);
            for(int ci=0;ci<g_ngcats;ci++) fprintf(stderr,"tl-run: DUMP cat cls=%#llx inst=%#llx class=%#llx\n",(unsigned long long)g_gcats[ci].cls,(unsigned long long)g_gcats[ci].inst_ml,(unsigned long long)g_gcats[ci].class_ml);
        }
        cpu.x[0]=0; cpu.pc=strip_pac(cpu.x[30]); return true;
    }
    host_dispatch:;
    void *meth=guest_host_meth;
    if(!meth&&is_super){
        uint64_t sup=rd_mem(cpu.x[0]+8,8);
        meth=p_getinst_fn((void*)sup,hsel);
        if(!meth) meth=p_getcls_fn((void*)sup,hsel);
        if(!meth&&tl_recv_is_class(recv)) meth=p_getcls_fn((void*)recv,hsel);
    } else if(!meth) {
        void *cls=p_object_getClass_fn((void*)recv);
        if(cls){ meth=p_getinst_fn(cls,hsel); if(!meth) meth=p_getcls_fn(cls,hsel); }
        if(!meth&&tl_recv_is_class(recv)) meth=p_getcls_fn((void*)recv,hsel);
    }
    uint64_t *gs=(uint64_t*)(uintptr_t)cpu.sp;
    if(!meth){
        long r=tl_host_call(fn,(long)recv,(long)(intptr_t)hsel,cpu.x[2],cpu.x[3],cpu.x[4],cpu.x[5],gs,8);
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
    ObjCType rti0; objc_classify(retcopy,&rti0);
    /* SysV classification of the return value: MEMORY class structs need a hidden
       sret pointer host-side (use a temp + objc_msgSend_stret), even when the guest
       side expects register return (HFA) or GP-pair return. */
    int use_sret = is_stret;
    if(rti0.is_struct){
        if(rti0.size>16) use_sret=1;
        else if(!rti0.is_fp_hfa && rti0.fp_leaves>0) use_sret=1; /* mixed FP+GP */
        else if(!rti0.is_fp_hfa && rti0.size>8) use_sret=1;      /* GP pair: would need rdx capture */
    }
    unsigned char sret_tmp[512]; memset(sret_tmp,0,sizeof(sret_tmp));
    uint64_t gp[6]={0}; unsigned __int128 fp[8]={0};
    unsigned char stackbytes[512]={0}; int nsb=0;
    unsigned char structbuf[1024]; int structoff=0;
    int gp_dst=0;
    if(use_sret) gp[gp_dst++]=(uint64_t)(uintptr_t)sret_tmp;
    gp[gp_dst++]= recv;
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
                if(ti.all_float && !ti.all_double){
                    for(int k=0;k<ti.fp_leaves;k++){ uint32_t fv=(uint32_t)cpu.v[fp_src+k][0]; memcpy(srcb+k*4,&fv,4); }
                    fp_src+=ti.fp_leaves;
                } else { for(int k=0;k<ti.fp_leaves;k++){ uint64_t v=cpu.v[fp_src+k][0]; memcpy(srcb+k*8,&v,8); } fp_src+=ti.fp_leaves; }
                /* SysV: one eightbyte per xmm register (low 64 bits), not packed */
                int slots=(int)((ti.size+7)/8);
                for(int s2=0;s2<slots&&fp_dst<8;s2++){ uint64_t eb; memcpy(&eb,srcb+s2*8,8); fp[fp_dst++]=eb; }
                /* AppKit geometry IMPs also read the struct from the stack arg area
                   (native codegen stores it there too) — mirror that. */
                if(nsb+(int)ti.size<=(int)sizeof(stackbytes)){ memcpy(stackbytes+nsb,srcb,ti.size); nsb+=((int)ti.size+7)&~7; }
            } else {
                /* SysV: HFA structs go in xmm registers (first two xmm slots), overflow to stack.
                   (Verified against native clang codegen for NSRect args.) */
                unsigned char srcb[256]; memset(srcb,0,sizeof(srcb));
                int cpsz=ti.size<256?(int)ti.size:256;
                if(ti.all_float&&!ti.all_double){
                    for(int k=0;k<ti.fp_leaves;k++){ uint32_t fv=(uint32_t)cpu.v[fp_src++][0]; if(k*4+4<=cpsz) memcpy(srcb+k*4,&fv,4); }
                } else {
                    for(int k=0;k<ti.fp_leaves;k++){ uint64_t v=cpu.v[fp_src++][0]; if(k*8+8<=cpsz) memcpy(srcb+k*8,&v,8); }
                }
                if(g_trace_imports){ double dv[4]={0}; for(int k=0;k<4&&k*8<cpsz;k++) memcpy(&dv[k],srcb+k*8,8); fprintf(stderr,"tl-run: HFA>16 arg size=%lu leaves=%d vals=%g %g %g %g\n",ti.size,ti.fp_leaves,dv[0],dv[1],dv[2],dv[3]); }
                int slots=(int)((ti.size+15)/16); if(slots>2) slots=2;
                if(fp_dst+slots<=8){
                    for(int s2=0;s2<slots;s2++){ memcpy(&fp[fp_dst],srcb+s2*16,16); fp_dst++; }
                    /* mirror native codegen: full struct copy also on the stack */
                    if(nsb+cpsz<=(int)sizeof(stackbytes)){ memcpy(stackbytes+nsb,srcb,cpsz); nsb+=(cpsz+7)&~7; }
                } else {
                    if(nsb+cpsz<=(int)sizeof(stackbytes)){ memcpy(stackbytes+nsb,srcb,cpsz); nsb+=(cpsz+7)&~7; }
                }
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
            /* Darwin arm64: composites >16B passed by invisible reference (pointer in GP reg);
               SysV: MEMORY class also takes a pointer in a GP register -> pass through. */
            uint64_t pv= gp_src<8? cpu.x[gp_src++] : gs[gs_idx++];
            if(gp_dst<6) gp[gp_dst++]=pv;
            else if(nsb+8<=(int)sizeof(stackbytes)){ memcpy(stackbytes+nsb,&pv,8); nsb+=8; }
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
    if(g_trace_imports){ double d0=0,d1=0,e0=0,e1=0; memcpy(&d0,&fp[0],8); memcpy(&d1,(unsigned char*)&fp[0]+8,8); memcpy(&e0,&fp[1],8); memcpy(&e1,(unsigned char*)&fp[1]+8,8); fprintf(stderr,"tl-run: msgSend %s recv=%#llx nfp=%d nsb=%d gp=%#llx %#llx %#llx %#llx %#llx %#llx fp0=%g,%g fp1=%g,%g\n",selbuf,(unsigned long long)recv,fp_dst,nsb,(unsigned long long)gp[0],(unsigned long long)gp[1],(unsigned long long)gp[2],(unsigned long long)gp[3],(unsigned long long)gp[4],(unsigned long long)gp[5],d0,d1,e0,e1); }
    for(int i=2;i<6;i++) if(guest_obj_like(gp[i])){ void *px=tl_proxy_for(gp[i]); if(px) gp[i]=(uint64_t)(uintptr_t)px; }
    for(int off=0;off+8<=nsb;off+=8){ uint64_t w; memcpy(&w,stackbytes+off,8); if(guest_obj_like(w)){ void *px=tl_proxy_for(w); if(px){ uint64_t pw=(uint64_t)(uintptr_t)px; memcpy(stackbytes+off,&pw,8); } } }
    unsigned __int128 fpout=0;
    void *call_fn = (use_sret && p_objc_msgSend_stret_fn) ? (void*)p_objc_msgSend_stret_fn : fn;
    long r=tl_host_call_fp(call_fn,gp[0],gp[1],gp[2],gp[3],gp[4],gp[5],fp,fp_dst,(uint64_t*)stackbytes,(nsb+7)/8,&fpout);
    if(use_sret){
        if(g_trace_imports){ double dv[4]={0}; for(int k=0;k<4;k++) memcpy(&dv[k],sret_tmp+k*8,8); fprintf(stderr,"tl-run: sret(%s) tmp=%g %g %g %g callfn=%p r=%#lx\n",selbuf,dv[0],dv[1],dv[2],dv[3],call_fn,r); }
        /* distribute temp-buffer result per guest (arm64/Darwin) return convention */
        if(rti0.is_fp_hfa){
            if(rti0.all_float&&!rti0.all_double){
                for(int li=0;li<rti0.fp_leaves&&li<4;li++){ uint32_t fv; memcpy(&fv,sret_tmp+li*4,4); cpu.v[li][0]=fv; cpu.v[li][1]=0; }
            } else {
                for(int li=0;li<rti0.fp_leaves&&li<4;li++){ uint64_t dv; memcpy(&dv,sret_tmp+li*8,8); cpu.v[li][0]=dv; cpu.v[li][1]=0; }
            }
            cpu.x[0]=0;
        } else if(rti0.size<=16){
            memcpy(&cpu.x[0],sret_tmp,8);
            if(rti0.size>8) memcpy(&cpu.x[1],sret_tmp+8,8);
        } else {
            if(cpu.x[8]) memcpy((void*)(uintptr_t)cpu.x[8],sret_tmp,rti0.size<512?rti0.size:512);
            cpu.x[0]=cpu.x[8];
        }
    } else {
        cpu.x[0]=(uint64_t)r;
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
    if(g_handler_stack!=MAP_FAILED) add_region((uint64_t)(uintptr_t)g_handler_stack,(uint64_t)(uintptr_t)g_handler_stack+ssz);
    return g_handler_stack!=MAP_FAILED;
}
int64_t run_guest_fn2(uint64_t fn,uint64_t a0,uint64_t a1){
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
void drain_atexit_filtered(uint64_t dso_filter){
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
static _Thread_local void **tlv_blocks=NULL;
static _Thread_local int tlv_blocks_cap=0;
static void* tl_tlv_bootstrap_impl(void*desc_ptr){
    uint64_t desc=(uint64_t)(uintptr_t)desc_ptr;
    TlvDesc *rec=NULL;
    for(int i=0;i<g_ntlv;i++) if(g_tlv[i].desc_addr==desc){ rec=&g_tlv[i]; break; }
    if(!rec){ if(g_trace_imports) fprintf(stderr,"tl-run: _tlv_bootstrap unknown descriptor %p\n",desc_ptr); return NULL; }
    int img=rec->image_id;
    if(img>=tlv_blocks_cap){
        int nc=tlv_blocks_cap?tlv_blocks_cap*2:64;
        while(nc<=img) nc*=2;
        tlv_blocks=realloc(tlv_blocks,nc*sizeof(void*));
        for(int i=tlv_blocks_cap;i<nc;i++) tlv_blocks[i]=NULL;
        tlv_blocks_cap=nc;
    }
    uint64_t off=rd_mem(desc+16,8);
    if(tlv_blocks[img]) return (char*)tlv_blocks[img]+off;
    size_t sz=rec->template_size?rec->template_size:64;
    size_t mapsz=(sz+4095)&~4095ULL;
    void *blk=mmap(NULL,mapsz,PROT_READ|PROT_WRITE,MAP_ANON|MAP_PRIVATE,-1,0);
    if(blk==MAP_FAILED){ blk=calloc(1,sz); }
    else add_region((uint64_t)(uintptr_t)blk,(uint64_t)(uintptr_t)blk+mapsz);
    if(rec->template_addr&&rec->template_size) memcpy(blk,(void*)(uintptr_t)rec->template_addr,rec->template_size<sz?rec->template_size:sz);
    tlv_blocks[img]=blk;
    for(int i=0;i<rec->n_init_funcs;i++) run_guest_fn2(rec->init_funcs[i],(uint64_t)(uintptr_t)blk,0);
    return (char*)blk+off;
}
typedef struct { uint64_t fn,arg; } TlvDtor;
static _Thread_local TlvDtor *tls_tlv_dtors=NULL;
static _Thread_local int tls_tlv_ndtors=0, tls_tlv_cap=0;
void drain_tlv_dtors(void){
    while(tls_tlv_ndtors>0){
        TlvDtor d=tls_tlv_dtors[--tls_tlv_ndtors];
        run_guest_handler(d.fn,d.arg);
    }
}
/* ---- guest dlopen/dlsym/dlclose/dlerror (agents-next/21 MVP) ---- */
typedef struct DlImg { char *realpath; uint64_t handle; GuestSym *syms; int nsyms; int refcount; struct DlImg *next; } DlImg;
static DlImg *g_dl_images=NULL;
static pthread_mutex_t g_dl_lock = PTHREAD_MUTEX_INITIALIZER;
static _Thread_local char g_dl_error[512];
static int dl_is_system_path(const char *path){
    return strstr(path,"/usr/lib/")||strstr(path,"/System/Library/")||strstr(path,"/Library/Apple/");
}
static int dl_probe_arm64(const char *path){
    FILE *f=fopen(path,"rb"); if(!f) return 0;
    unsigned char h[4]; int ok=0;
    if(fread(h,1,4,f)==4){
        if(h[0]==0xCF&&h[1]==0xFA&&h[2]==0xED&&h[3]==0xFE){ /* thin Mach-O 64 LE */
            uint32_t ct=0; if(fread(&ct,4,1,f)==1) ok=(ct==0x0100000C); /* CPU_TYPE_ARM64 */
        } else if(h[0]==0xCA&&h[1]==0xFE&&h[2]==0xBA&&h[3]==0xBE){ /* fat */
            unsigned char nb[4]; if(fread(nb,1,4,f)==4){
                uint32_t n=((uint32_t)nb[0]<<24)|((uint32_t)nb[1]<<16)|((uint32_t)nb[2]<<8)|nb[3];
                for(uint32_t i=0;i<n&&i<16;i++){
                    unsigned char a[8]; if(fread(a,1,8,f)!=8) break;
                    uint32_t ct=((uint32_t)a[0]<<24)|((uint32_t)a[1]<<16)|((uint32_t)a[2]<<8)|a[3];
                    if(ct==0x0100000Cu){ ok=1; break; }
                }
            }
        }
    }
    fclose(f); return ok;
}
static int dl_search_rec(const char *dir,int depth,const char *base,char *out,size_t outsz){
    if(depth<0) return 0;
    DIR *d=opendir(dir); if(!d) return 0;
    int found=0; struct dirent *e;
    while(!found && (e=readdir(d))){
        if(!strcmp(e->d_name,".")||!strcmp(e->d_name,"..")) continue;
        char pth[4096]; snprintf(pth,sizeof(pth),"%s/%s",dir,e->d_name);
        struct stat st; if(stat(pth,&st)!=0) continue;
        if(S_ISREG(st.st_mode)&&!strcmp(e->d_name,base)){ snprintf(out,outsz,"%s",pth); found=1; }
        else if(S_ISDIR(st.st_mode)) found=dl_search_rec(pth,depth-1,base,out,outsz);
    }
    closedir(d); return found;
}
/* Returns malloc'd host path to an arm64 Mach-O for a guest dlopen() argument, or NULL
   (NULL => caller falls through to generic host dlopen). */
static char* dl_resolve_guest_path(const char *path){
    if(!path||!*path||dl_is_system_path(path)) return NULL;
    const char *base=strrchr(path,'/'); base=base?base+1:path;
    char execdir[4096];
    snprintf(execdir,sizeof(execdir),"%s",g_guest_exec_path?g_guest_exec_path:".");
    char *s=strrchr(execdir,'/'); if(s)*s=0;
    char cand[4096];
    #define DL_TRY(...) do{ snprintf(cand,sizeof(cand),__VA_ARGS__); if(access(cand,F_OK)==0&&dl_probe_arm64(cand)) return strdup(cand); }while(0)
    if(path[0]=='/') DL_TRY("%s",path);
    if(!strncmp(path,"@rpath/",7)){
        DL_TRY("%s/../Frameworks/%s",execdir,path+7);
        DL_TRY("%s/%s",execdir,path+7);
    }
    if(!strncmp(path,"@executable_path/",17)) DL_TRY("%s/%s",execdir,path+17);
    if(!strncmp(path,"@loader_path/",13)) DL_TRY("%s/%s",execdir,path+13);
    if(path[0]!='/'){
        DL_TRY("%s/%s",execdir,path);
        DL_TRY("./%s",path);
    }
    DL_TRY("%s/../Frameworks/%s",execdir,base);
    DL_TRY("%s/%s",execdir,base);
    #undef DL_TRY
    char root[4096]; snprintf(root,sizeof(root),"%s/../..",execdir);
    char found[4096];
    if(dl_search_rec(root,4,base,found,sizeof(found))&&dl_probe_arm64(found)) return strdup(found);
    return NULL;
}
static DlImg* dl_find_handle(uint64_t h){
    DlImg *r=NULL;
    pthread_mutex_lock(&g_dl_lock);
    for(DlImg *im=g_dl_images;im;im=im->next) if(im->handle==h){ r=im; break; }
    pthread_mutex_unlock(&g_dl_lock);
    return r;
}
static uint64_t dl_lookup_in_image(DlImg *im,const char *name){
    char ubuf[512];
    for(int i=0;i<im->nsyms;i++) if(!strcmp(im->syms[i].name,name)) return im->syms[i].addr;
    if(name[0]!='_'){
        snprintf(ubuf,sizeof(ubuf),"_%s",name);
        for(int i=0;i<im->nsyms;i++) if(!strcmp(im->syms[i].name,ubuf)) return im->syms[i].addr;
    }
    return 0;
}
static void dl_read_guest_str(uint64_t sp,char *buf,size_t bufsz){
    size_t i=0;
    for(;i+1<bufsz;i++){ char c=(char)rd_mem(sp+i,1); buf[i]=c; if(!c) break; }
    buf[bufsz-1]=0;
}
/* libc++ basic_string layout mismatch: guest code was compiled with the classic
   layout (short: data@0, size/is_long in byte 23; long: data@0,size@8,cap63/is_long@16+63bit)
   while host libc++ (macOS 15, abi ne190102) uses the alternate layout
   (short: size/is_long in byte 0, data@1; long: is_long/cap@0, size@8, data@16).
   Convert guest string objects to alternate before host calls, back afterwards. */
static void str_c2a(unsigned char *p){
    if(p[23]&0x80){ uint64_t data,size,w2; memcpy(&data,p,8); memcpy(&size,p+8,8); memcpy(&w2,p+16,8);
        uint64_t nw0=(w2&0x7FFFFFFFFFFFFFFEULL)|1; /* host layout stores cap/endian_factor(2) in bits1..63: word = is_long | cap (cap even) */
        memcpy(p,&nw0,8); memcpy(p+8,&size,8); memcpy(p+16,&data,8);
    } else { unsigned sz=p[23]&0x7F; if(sz>22) sz=22; unsigned char buf[24]; memcpy(buf,p,24);
        memset(p,0,24); p[0]=(unsigned char)(sz<<1); memcpy(p+1,buf,sz);
    }
}
static void str_a2c(unsigned char *p){
    uint64_t w0; memcpy(&w0,p,8);
    if(w0&1){ uint64_t cap=(w0>>1)<<1,size,data; memcpy(&size,p+8,8); memcpy(&data,p+16,8); /* host cap field is actual/2 */
        uint64_t w2=cap|(1ULL<<63);
        memcpy(p,&data,8); memcpy(p+8,&size,8); memcpy(p+16,&w2,8);
    } else { unsigned sz=(unsigned)(p[0]>>1); if(sz>22) sz=22; unsigned char buf[24]; memcpy(buf,p,24);
        memset(p,0,24); memcpy(p,buf+1,sz); p[23]=(unsigned char)sz;
    }
}
static void str_sanity(const unsigned char *p, const char *tag, const char *fn){
    if(!getenv("TL_STR_SANITY")) return;
    int bad=0;
    if(p[23]&0x80){
        uint64_t data,size,w2; memcpy(&data,p,8); memcpy(&size,p+8,8); memcpy(&w2,p+16,8);
        uint64_t cap=w2&0x7FFFFFFFFFFFFFFFULL;
        if(size>cap||cap>(1ULL<<31)||!data) bad=1;
        else if(((unsigned char*)(uintptr_t)data)[size]!=0) bad=2;
    } else {
        unsigned sz=p[23]&0x7F;
        if(sz>22||p[sz]!=0) bad=3;
    }
    if(bad){
        fprintf(stderr,"STRSANITY tag=%s fn=%s bad=%d obj=%p bytes:",tag,fn,bad,(void*)p);
        for(int i=0;i<24;i++) fprintf(stderr," %02x",p[i]);
        fprintf(stderr,"\n");
        /* don't abort: first violation of interest is printed; abort_on_first via env */
        if(getenv("TL_STR_SANITY_ABORT")) abort();
    }
}
static int str_obj_ok(uint64_t a){ return a!=0; } /* this/out pointers from guest code are valid by construction (guest regions or host heap where guest new landed) */
/* Silent classic-layout sanity probe for distinguishing std::string object
   pointers from char* arguments (e.g. free operator+ overloads). */
static int str_looks_classic(uint64_t a){
    if(!a||a<0x100000000ULL) return 0;
    unsigned char p[24];
    for(int i=0;i<3;i++){ uint64_t w; if(!guest_safe_rd64(a+i*8,&w)) return 0; memcpy(p+i*8,&w,8); }
    if(p[23]&0x80){
        uint64_t data,size,w2; memcpy(&data,p,8); memcpy(&size,p+8,8); memcpy(&w2,p+16,8);
        uint64_t cap=w2&0x7FFFFFFFFFFFFFFFULL;
        if(!data||size>cap||cap>(1ULL<<31)) return 0;
        if(size>=8){
            uint64_t tail; if(!guest_safe_rd64(data+(size&~7ULL),&tail)) return 0;
            unsigned char tb[8]; memcpy(tb,&tail,8); if(tb[size%8]!=0) return 0;
        } else {
            uint64_t w; if(!guest_safe_rd64(data,&w)) return 0;
            unsigned char tb[8]; memcpy(tb,&w,8); if(tb[size]!=0) return 0;
        }
        return 1;
    }
    unsigned sz=p[23]&0x7F;
    if(sz>22||p[sz]!=0) return 0;
    return 1;
}

/* ---- GCD block proxies: forward guest blocks via dispatch_*_f with a host trampoline ---- */
static int guest_block_invoke(uint64_t block,uint64_t *out_invoke){
    if(!block||block<0x100000000ULL) return 0;
    uint64_t inv=0;
    if(!guest_safe_rd64(block+16,&inv)) return 0;
    if(!inv||!in_regions(inv,4)) return 0;
    *out_invoke=inv;
    return 1;
}
static void tl_block_trampoline(void *ctx){
    uint64_t block=(uint64_t)(uintptr_t)ctx, inv=0;
    if(!guest_block_invoke(block,&inv)) return;
    uint64_t gp[8]={0}; unsigned __int128 fp[8]={0};
    gp[0]=block;
    guest_call_imp_regs(inv,block,gp,fp,NULL,0,0);
}
static void *tl_resolve_dispatch_f(const char *name){
    static void *cache[8]={0}; static const char *names[8]={0};
    for(int i=0;i<8;i++) if(names[i]&&!strcmp(names[i],name)) return cache[i];
    void *h=dlopen("/usr/lib/system/libdispatch.dylib",RTLD_NOW|RTLD_GLOBAL);
    void *f=h?dlsym(h,name):NULL;
    if(!f) f=dlsym(RTLD_DEFAULT,name);
    for(int i=0;i<8;i++) if(!names[i]){ names[i]=name; cache[i]=f; break; }
    return f;
}

void host_call_dispatch(const char*name,void*fn){
    {
        const char *bn=name+(name[0]=='_'?1:0);
        uint64_t binv=0;
        if((!strcmp(bn,"_Block_copy")||!strcmp(bn,"Block_copy"))&&guest_block_invoke(cpu.x[0],&binv)){
            cpu.x[0]=cpu.x[0]; cpu.pc=strip_pac(cpu.x[30]); return; /* leak: keep guest block stable */
        }
        if((!strcmp(bn,"_Block_release")||!strcmp(bn,"Block_release"))&&guest_block_invoke(cpu.x[0],&binv)){
            cpu.x[0]=0; cpu.pc=strip_pac(cpu.x[30]); return;
        }
        if(!strcmp(bn,"dispatch_async")||!strcmp(bn,"dispatch_sync")){
            if(guest_block_invoke(cpu.x[1],&binv)){
                const char *fname=!strcmp(bn,"dispatch_async")?"dispatch_async_f":"dispatch_sync_f";
                void *ff=tl_resolve_dispatch_f(fname);
                if(ff){
                    long r=tl_host_call(ff,(long)cpu.x[0],(long)cpu.x[1],(long)(uintptr_t)tl_block_trampoline,0,0,0,NULL,0);
                    cpu.x[0]=(uint64_t)r; cpu.pc=strip_pac(cpu.x[30]); return;
                }
                fprintf(stderr,"tl-run: %s with guest block but %s unavailable -> dropping block\n",bn,fname);
                cpu.x[0]=0; cpu.pc=strip_pac(cpu.x[30]); return;
            }
        }
        if(!strcmp(bn,"dispatch_once")){
            if(guest_block_invoke(cpu.x[1],&binv)){
                void *ff=tl_resolve_dispatch_f("dispatch_once_f");
                if(ff){
                    long r=tl_host_call(ff,(long)cpu.x[0],(long)cpu.x[1],(long)(uintptr_t)tl_block_trampoline,0,0,0,NULL,0);
                    (void)r; cpu.pc=strip_pac(cpu.x[30]); return;
                }
            }
        }
        if(!strcmp(bn,"dispatch_after")){
            if(guest_block_invoke(cpu.x[2],&binv)){
                void *ff=tl_resolve_dispatch_f("dispatch_after_f");
                if(ff){
                    long r=tl_host_call(ff,(long)cpu.x[0],(long)cpu.x[1],(long)cpu.x[2],(long)(uintptr_t)tl_block_trampoline,0,0,NULL,0);
                    (void)r; cpu.x[0]=0; cpu.pc=strip_pac(cpu.x[30]); return;
                }
            }
        }
    }
    if(!strcmp(name,"NSGetExecutablePath")||!strcmp(name,"_NSGetExecutablePath")){
        char *buf=(char*)(uintptr_t)cpu.x[0]; uint32_t *szp=(uint32_t*)(uintptr_t)cpu.x[1];
        size_t need=g_guest_exec_path?strlen(g_guest_exec_path)+1:0;
        if(!buf||!szp||*szp<need){ if(szp)*szp=(uint32_t)need; cpu.x[0]=(uint64_t)-1; }
        else { memcpy(buf,g_guest_exec_path,need); *szp=(uint32_t)need; cpu.x[0]=0; }
        cpu.pc=strip_pac(cpu.x[30]); return;
    }
    if(!strcmp(name,"dyld_get_image_name")||!strcmp(name,"_dyld_get_image_name")){
        cpu.x[0]= (cpu.x[0]==0 && g_guest_exec_path)? (uint64_t)(uintptr_t)g_guest_exec_path : 0;
        cpu.pc=strip_pac(cpu.x[30]); return;
    }
    if(!strcmp(name,"dyld_get_image_header")||!strcmp(name,"_dyld_get_image_header")){
        cpu.x[0]= (cpu.x[0]==0)? g_guest_image_actual : 0;
        cpu.pc=strip_pac(cpu.x[30]); return;
    }
    if(!strcmp(name,"dyld_get_image_vmaddr_slide")||!strcmp(name,"_dyld_get_image_vmaddr_slide")){
        cpu.x[0]= (cpu.x[0]==0)? g_slide : 0;
        cpu.pc=strip_pac(cpu.x[30]); return;
    }
    if(!strcmp(name,"dyld_image_count")||!strcmp(name,"_dyld_image_count")){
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
    if(!strcmp(name,"_tlv_bootstrap")||!strcmp(name,"tlv_bootstrap")){
        cpu.x[0]=(uint64_t)(uintptr_t)tl_tlv_bootstrap_impl((void*)(uintptr_t)cpu.x[0]);
        cpu.pc=strip_pac(cpu.x[30]); return;
    }
    if(!strcmp(name,"__tlv_atexit")||!strcmp(name,"_tlv_atexit")||!strcmp(name,"__cxa_thread_atexit")||!strcmp(name,"_cxa_thread_atexit")){
        if(tls_tlv_ndtors>=tls_tlv_cap){ tls_tlv_cap=tls_tlv_cap?tls_tlv_cap*2:16; tls_tlv_dtors=realloc(tls_tlv_dtors,tls_tlv_cap*sizeof(TlvDtor)); }
        tls_tlv_dtors[tls_tlv_ndtors].fn=cpu.x[0];
        tls_tlv_dtors[tls_tlv_ndtors].arg=cpu.x[1];
        tls_tlv_ndtors++;
        cpu.x[0]=0; cpu.pc=strip_pac(cpu.x[30]); return;
    }
    if(!strcmp(name,"__call_once")){
        static struct { uint64_t ctrl; int done; } once2_shadow[1024];
        static int nshadow2=0;
        uint64_t ctrl=cpu.x[0];
        pthread_mutex_lock(&g_pthread_once_lock);
        int done=0;
        for(int i=0;i<nshadow2;i++) if(once2_shadow[i].ctrl==ctrl){ done=once2_shadow[i].done; break; }
        /* libc++ __call_once control: 0=uninit (also treat guest word 2 as done) */
        if(!done && rd_mem(ctrl,8)==2) done=2;
        if(!done){
            run_guest_fn2(cpu.x[1],cpu.x[2],0);
            if(nshadow2<1024){ once2_shadow[nshadow2].ctrl=ctrl; once2_shadow[nshadow2].done=1; nshadow2++; }
        }
        pthread_mutex_unlock(&g_pthread_once_lock);
        cpu.x[0]=0; cpu.pc=strip_pac(cpu.x[30]); return;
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
        uint64_t len=cpu.x[1];
        uint64_t prot=cpu.x[2]&~4ULL;       /* strip PROT_EXEC for host */
        uint64_t flags=cpu.x[3]&~0x800ULL;  /* strip MAP_JIT for host */
        if(flags&0x10ULL){ /* MAP_FIXED: must not clobber existing regions */
            uint64_t a=cpu.x[0];
            int contained=0, overlaps=0;
            pthread_mutex_lock(&g_regions_lock);
            for(int i=0;i<g_nregions;i++){
                if(a<g_regions[i].hi && a+len>g_regions[i].lo){
                    overlaps=1;
                    if(a>=g_regions[i].lo && a+len<=g_regions[i].hi) contained=1;
                    break;
                }
            }
            pthread_mutex_unlock(&g_regions_lock);
            if(overlaps&&!contained){ errno=EINVAL; cpu.x[0]=(uint64_t)-1; cpu.pc=strip_pac(cpu.x[30]); return; }
        }
        long r=tl_host_call(fn,cpu.x[0],len,prot,flags,cpu.x[4],cpu.x[5],NULL,0);
        if(r!=(long)-1 && r>0) add_region((uint64_t)r,(uint64_t)r+len);
        cpu.x[0]=(uint64_t)r; cpu.pc=strip_pac(cpu.x[30]); return;
    }
    if(!strcmp(name,"mprotect")){
        /* registry-only: host pages stay RW (interpreter never executes host-side) */
        cpu.x[0]=0; cpu.pc=strip_pac(cpu.x[30]); return;
    }
    if(!strcmp(name,"munmap")){
        long r=tl_host_call(fn,cpu.x[0],cpu.x[1],0,0,0,0,NULL,0);
        if(r==0) remove_region_range(cpu.x[0],cpu.x[0]+cpu.x[1]);
        cpu.x[0]=(uint64_t)r; cpu.pc=strip_pac(cpu.x[30]); return;
    }
    if(!strcmp(name,"pthread_jit_write_protect_np")){
        cpu.x[0]=1; cpu.pc=strip_pac(cpu.x[30]); return;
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

    {   /* objc_setProperty family for guest/mirror receivers: plain store at ivar offset */
        const char *pn=name+(name[0]=='_'?1:0);
        if(!strncmp(pn,"objc_setProperty",16)||!strncmp(pn,"objc_getProperty",16)){
            int is_get=!strncmp(pn,"objc_getProperty",16);
            uint64_t self=cpu.x[0];
            int recv_ok = self&&(guest_obj_like(self)||in_regions(self,8)||(p_object_getClass_fn&&tl_guest_klass_of_class(p_object_getClass_fn((void*)(uintptr_t)self))));
            if(recv_ok){
                uint64_t off;
                if(is_get){
                    off=cpu.x[2];
                    uint64_t v=0;
                    if(self+off>=self) memcpy(&v,(void*)(uintptr_t)(self+off),8);
                    cpu.x[0]=v; cpu.pc=strip_pac(cpu.x[30]); return;
                }
                if(!strcmp(pn,"objc_setProperty")) off=cpu.x[5];
                else off=cpu.x[3];
                uint64_t val=cpu.x[2];
                /* copy semantics for guest blocks: keep pointer (leak model, see _Block_copy) */
                if(self+off>=self) *(uint64_t*)(uintptr_t)(self+off)=val;
                cpu.x[0]=0; cpu.pc=strip_pac(cpu.x[30]); return;
            }
        }
    }
    {   /* retain/release/weak for guest objects: leak model + plain pointer weak slots */
        static const char *retain_names[]={"objc_retain","objc_autorelease","objc_claimAutoreleasedReturnValue","objc_retainAutoreleaseReturnValue","objc_retainAutoreleasedReturnValue","objc_autoreleaseReturnValue",NULL};
        static const char *release_names[]={"objc_release",NULL};
        int is_retain=0,is_release=0;
        for(int i=0;retain_names[i];i++) if(!strcmp(name,retain_names[i])||!strcmp(name+ (name[0]=='_'?1:0), retain_names[i])) is_retain=1;
        for(int i=0;release_names[i];i++) if(!strcmp(name,release_names[i])||!strcmp(name+ (name[0]=='_'?1:0), release_names[i])) is_release=1;
        if(g_trace_imports&&is_release&&cpu.x[0]&&cpu.x[0]<0x100000000ULL){
            uint64_t m80=0; if(cpu.x[20]&&cpu.x[20]>=0x100000000ULL) guest_safe_rd64(cpu.x[20]+80,&m80);
            fprintf(stderr,"tl-run: release-small x0=%#llx lr=%#llx x19=%#llx x20=%#llx mem[x20+80]=%#llx\n",(unsigned long long)cpu.x[0],(unsigned long long)cpu.x[30],(unsigned long long)cpu.x[19],(unsigned long long)cpu.x[20],(unsigned long long)m80);
        }
        if((is_retain||is_release)&&guest_obj_like(cpu.x[0])){
            cpu.x[0]= is_retain? cpu.x[0]:0; cpu.pc=strip_pac(cpu.x[30]); return;
        }
        if(!strcmp(name,"objc_storeStrong")||!strcmp(name,"_objc_storeStrong")){
            uint64_t slot=cpu.x[0], val=cpu.x[1], old=0;
            int gl = guest_obj_like(val) || (slot&&guest_safe_rd64(slot,&old)&&guest_obj_like(old));
            if(gl&&slot){ *(uint64_t*)(uintptr_t)slot=val; cpu.x[0]=val; cpu.pc=strip_pac(cpu.x[30]); return; }
        }
        const char *wn=name+(name[0]=='_'?1:0);
        if(!strcmp(wn,"objc_initWeak")||!strcmp(wn,"objc_storeWeak")){
            if(cpu.x[0]&&guest_obj_like(cpu.x[1])){
                *(uint64_t*)(uintptr_t)cpu.x[0]=cpu.x[1];
                cpu.x[0]=cpu.x[1]; cpu.pc=strip_pac(cpu.x[30]); return;
            }
        }
        if(!strcmp(wn,"objc_loadWeak")||!strcmp(wn,"objc_loadWeakRetained")){
            uint64_t v=0;
            if(cpu.x[0]&&guest_safe_rd64(cpu.x[0],&v)&&guest_obj_like(v)){
                cpu.x[0]=v; cpu.pc=strip_pac(cpu.x[30]); return;
            }
        }
        if(!strcmp(wn,"objc_destroyWeak")){
            uint64_t v=0;
            if(cpu.x[0]&&guest_safe_rd64(cpu.x[0],&v)&&guest_obj_like(v)){
                *(uint64_t*)(uintptr_t)cpu.x[0]=0;
                cpu.x[0]=cpu.x[0]; cpu.pc=strip_pac(cpu.x[30]); return;
            }
        }
        if(!strcmp(wn,"objc_copyWeak")||!strcmp(wn,"objc_moveWeak")){
            uint64_t v=0;
            if(cpu.x[1]&&guest_safe_rd64(cpu.x[1],&v)&&guest_obj_like(v)){
                if(cpu.x[0]) *(uint64_t*)(uintptr_t)cpu.x[0]=v;
                if(!strcmp(wn,"objc_moveWeak")&&cpu.x[1]) *(uint64_t*)(uintptr_t)cpu.x[1]=0;
                cpu.x[0]=v; cpu.pc=strip_pac(cpu.x[30]); return;
            }
        }
    }
    if(!strcmp(name,"objc_alloc")||!strcmp(name,"_objc_alloc")||!strcmp(name,"objc_alloc_init")||!strcmp(name,"_objc_alloc_init")){
        uint64_t kc=cpu.x[0];
        if(kc&&in_regions(kc,40)){
            uint64_t ro=rd_mem(kc+32,8);
            if(ro&&in_regions(ro,32)){
                char nm[64];
                if(guest_read_objc_str(rd_mem(ro+24,8),nm,sizeof(nm))){
                    unsigned char *obj=(unsigned char*)(uintptr_t)guest_alloc_instance(kc);
                    if(obj&&strstr(name,"alloc_init")){
                        GuestMethodInfo mi; uint64_t hs=0;
                        if(guest_lookup_method2(kc,kc,0,"init",&mi,&hs)&&mi.imp){
                            cpu.x[0]=(uint64_t)(uintptr_t)obj;
                            guest_call_imp(mi.imp,(uint64_t)(uintptr_t)obj);
                            return;
                        }
                    }
                    cpu.x[0]=(uint64_t)(uintptr_t)obj; cpu.pc=strip_pac(cpu.x[30]); return;
                }
            }
        }
        /* fall through generic for host classes */
    }
    if(!strcmp(name,"object_create")||!strcmp(name,"class_createInstance")||!strcmp(name,"_object_create")||!strcmp(name,"_class_createInstance")){
        uint64_t kc=cpu.x[0];
        if(kc&&in_regions(kc,40)){
            uint64_t ro=rd_mem(kc+32,8);
            if(ro&&in_regions(ro,32)){
                unsigned char *obj=(unsigned char*)(uintptr_t)guest_alloc_instance(kc);
                cpu.x[0]=(uint64_t)(uintptr_t)obj; cpu.pc=strip_pac(cpu.x[30]); return;
            }
        }
        /* fall through generic */
    }
    if(!strcmp(name,"_objc_getClass")||!strcmp(name,"objc_getClass")){
        char nb[512]; dl_read_guest_str(cpu.x[0],nb,sizeof(nb));
        uint64_t kc=guest_class_lookup(nb);
        if(kc){ cpu.x[0]=kc; cpu.pc=strip_pac(cpu.x[30]); return; }
        /* fall through to generic host call (returns NULL) */
    }
    if(!strcmp(name,"dlopen")){
        if(cpu.x[0]){
            char gpath[1024]; dl_read_guest_str(cpu.x[0],gpath,sizeof(gpath));
            if(strstr(gpath,"libSDL")){
                const char *hostp=strstr(gpath,"libSDL3")?"/usr/local/lib/libSDL3.dylib":"/usr/local/lib/libSDL2-2.0.0.dylib";
                void *hh=dlopen(hostp,RTLD_NOW|RTLD_GLOBAL);
                if(getenv("TL_TRACE_DL")) fprintf(stderr,"tl-run: dlopen(%s) -> hostSDL %s handle=%p\n",gpath,hostp,hh);
                cpu.x[0]=(uint64_t)(uintptr_t)hh; cpu.pc=strip_pac(cpu.x[30]); return;
            }
            char *hp=dl_resolve_guest_path(gpath);
            if(hp){
                char rp[4096]; const char *key=realpath(hp,rp)?rp:hp;
                pthread_mutex_lock(&g_dl_lock);
                DlImg *ex=NULL;
                for(DlImg *im=g_dl_images;im;im=im->next) if(!strcmp(im->realpath,key)){ ex=im; break; }
                if(ex){ ex->refcount++; pthread_mutex_unlock(&g_dl_lock); free(hp);
                    cpu.x[0]=ex->handle; cpu.pc=strip_pac(cpu.x[30]); return; }
                pthread_mutex_unlock(&g_dl_lock);
                uint64_t actual=guest_load_image_at_runtime(hp);
                if(!actual){
                    snprintf(g_dl_error,sizeof(g_dl_error),"dlopen(%s): tl guest-load failed",gpath);
                    free(hp); cpu.x[0]=0; cpu.pc=strip_pac(cpu.x[30]); return;
                }
                DlImg *im=calloc(1,sizeof(DlImg));
                im->realpath=strdup(key); im->handle=actual|1; im->refcount=1;
                im->syms=g_dl_capture; im->nsyms=g_dl_capture_n;
                g_dl_capture=NULL; g_dl_capture_n=0; g_dl_capture_cap=0;
                pthread_mutex_lock(&g_dl_lock);
                im->next=g_dl_images; g_dl_images=im;
                pthread_mutex_unlock(&g_dl_lock);
                if(getenv("TL_TRACE_DL")) fprintf(stderr,"tl-run: dlopen(%s) -> guest %s handle=%#llx syms=%d\n",gpath,hp,(unsigned long long)im->handle,im->nsyms);
                free(hp);
                cpu.x[0]=im->handle; cpu.pc=strip_pac(cpu.x[30]); return;
            }
        }
        /* else: fall through to generic host dlopen below */
    }
    if(!strcmp(name,"dlclose")){
        DlImg *im=dl_find_handle(cpu.x[0]);
        if(im){ pthread_mutex_lock(&g_dl_lock); if(im->refcount>0) im->refcount--; pthread_mutex_unlock(&g_dl_lock);
            cpu.x[0]=0; cpu.pc=strip_pac(cpu.x[30]); return; } /* leak mapping by design */
    }
    if(!strcmp(name,"dlerror")){
        if(g_dl_error[0]){ cpu.x[0]=(uint64_t)(uintptr_t)g_dl_error; g_dl_error[0]=0; }
        else cpu.x[0]=0;
        cpu.pc=strip_pac(cpu.x[30]); return;
    }
    if(!strcmp(name,"dlsym")){
        char buf[1024]; dl_read_guest_str(cpu.x[1],buf,sizeof(buf));
        DlImg *im=dl_find_handle(cpu.x[0]);
        if(getenv("TL_TRACE_DL")) fprintf(stderr,"tl-run: dlsym(handle=%#llx,name=%s) guestimg=%d\n",(unsigned long long)cpu.x[0],buf,im!=NULL);
        uint64_t main_handle=g_guest_image_actual?(g_guest_image_actual|1):0;
        if(im){
            uint64_t ga=dl_lookup_in_image(im,buf);
            if(!ga) snprintf(g_dl_error,sizeof(g_dl_error),"dlsym(%s): symbol not found in guest image",buf);
            cpu.x[0]=ga; cpu.pc=strip_pac(cpu.x[30]); return;
        }
        if(cpu.x[0]==main_handle){
            uint64_t ga=guest_sym_lookup(buf);
            if(!ga&&buf[0]!='_'){ char ub[1056]; snprintf(ub,sizeof(ub),"_%s",buf); ga=guest_sym_lookup(ub); }
            cpu.x[0]=ga; cpu.pc=strip_pac(cpu.x[30]); return;
        }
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
    if(strstr(name,"__fs10filesystem")){
        /* std::filesystem::path starts with a basic_string (classic in guest, alternate in host).
           x0 is always a path* here (member this or free-function first arg); convert its string. */
        int conv_x1 = strstr(name,"ERKS")!=NULL && cpu.x[1]!=cpu.x[0] && str_obj_ok(cpu.x[1]);
        if(str_obj_ok(cpu.x[0])) str_c2a((unsigned char*)(uintptr_t)cpu.x[0]);
        if(conv_x1) str_c2a((unsigned char*)(uintptr_t)cpu.x[1]);
        int sret_status = strstr(name,"__statusE")||strstr(name,"symlink_statusE");
        if(sret_status){ /* returns file_status (2 enums = 8 bytes) via sret */
            unsigned char tmp[16]; memset(tmp,0,sizeof(tmp));
            tl_host_call(fn,(long)(uintptr_t)tmp,(long)cpu.x[0],(long)cpu.x[1],(long)cpu.x[2],(long)cpu.x[3],(long)cpu.x[4],NULL,0);
            if(str_obj_ok(cpu.x[0])) str_a2c((unsigned char*)(uintptr_t)cpu.x[0]);
            if(cpu.x[8]!=0) memcpy((void*)(uintptr_t)cpu.x[8],tmp,8);
            cpu.x[0]=cpu.x[8]; cpu.pc=strip_pac(cpu.x[30]); return;
        }
        int sret_path = strstr(name,"10__filenameE")||strstr(name,"13__parent_pathE")||strstr(name,"16__root_directoryE")||strstr(name,"9extensionE")||strstr(name,"4stemE")||strstr(name,"12__root_nameE")||strstr(name,"10root_pathE");
        int sret_string = strstr(name,"6stringB")!=NULL;
        if(sret_path||sret_string){
            unsigned char tmp[64]; memset(tmp,0,sizeof(tmp));
            tl_host_call(fn,(long)(uintptr_t)tmp,(long)cpu.x[0],(long)cpu.x[1],(long)cpu.x[2],(long)cpu.x[3],(long)cpu.x[4],NULL,0);
            if(str_obj_ok(cpu.x[0])) str_a2c((unsigned char*)(uintptr_t)cpu.x[0]);
            if(conv_x1) str_a2c((unsigned char*)(uintptr_t)cpu.x[1]);
            int sz=sret_path?32:24;
            if(cpu.x[8]!=0){
                memcpy((void*)(uintptr_t)cpu.x[8],tmp,sz);
                str_a2c((unsigned char*)(uintptr_t)cpu.x[8]);
            }
            cpu.x[0]=cpu.x[8]; cpu.pc=strip_pac(cpu.x[30]); return;
        }
        long r=tl_host_call(fn,(long)cpu.x[0],(long)cpu.x[1],(long)cpu.x[2],(long)cpu.x[3],(long)cpu.x[4],(long)cpu.x[5],NULL,0);
        if(str_obj_ok(cpu.x[0])) str_a2c((unsigned char*)(uintptr_t)cpu.x[0]);
        if(conv_x1) str_a2c((unsigned char*)(uintptr_t)cpu.x[1]);
        if(g_trace_imports) fprintf(stderr,"tl-run: pathcall %s -> %#lx\n",name,r);
        cpu.x[0]=(uint64_t)r; cpu.pc=strip_pac(cpu.x[30]); return;
    }
    { /* sret-returning host functions: arm64 passes result ptr in x8, SysV in rdi.
         Call with a host temp as hidden first arg, copy back to guest x8. */
      static const struct { const char *n; int sz; } sret_tab[]={
        {"_ZNSt3__19to_stringEj",24},{"_ZNSt3__19to_stringEi",24},{"_ZNSt3__19to_stringEl",24},
        {"_ZNSt3__19to_stringEm",24},{"_ZNSt3__19to_stringEx",24},{"_ZNSt3__19to_stringEy",24},
        {"_ZNSt3__112basic_stringIcNS_11char_traitsIcEENS_9allocatorIcEEE6substrEmm",24},
        {"_ZNKSt3__115basic_stringbufIcNS_11char_traitsIcEENS_9allocatorIcEEE3strEv",24},
        {"_ZNKSt3__110error_code7messageEv",24},
        {NULL,0}};
      for(int i=0;sret_tab[i].n;i++) if(!strcmp(name,sret_tab[i].n)){
        unsigned char tmp[512]; memset(tmp,0,sizeof(tmp));
        int conv_this = strstr(name,"basic_stringIc")!=NULL && str_obj_ok(cpu.x[0]);
        if(conv_this) str_c2a((unsigned char*)(uintptr_t)cpu.x[0]);
        tl_host_call(fn,(long)(uintptr_t)tmp,(long)cpu.x[0],(long)cpu.x[1],(long)cpu.x[2],(long)cpu.x[3],(long)cpu.x[4],NULL,0);
        if(conv_this) str_a2c((unsigned char*)(uintptr_t)cpu.x[0]);
        if(cpu.x[8]!=0){
          memcpy((void*)(uintptr_t)cpu.x[8],tmp,sret_tab[i].sz);
          if(sret_tab[i].sz==24) str_a2c((unsigned char*)(uintptr_t)cpu.x[8]); /* host alternate -> guest classic */
        }
        if(g_trace_imports) fprintf(stderr,"tl-run: sret host call %s -> x8=%#llx\n",name,(unsigned long long)cpu.x[8]);
        cpu.x[0]=cpu.x[8]; cpu.pc=strip_pac(cpu.x[30]); return;
      }
    }
    if(strstr(name,"St3__1pl")&&strstr(name,"12basic_string")){
        /* free std::operator+ overloads returning basic_string by value (sret):
           args may be (char*, string&), (string&, char*), (string&, string&) etc.
           Convert whichever arg pointers actually hold classic-layout strings. */
        unsigned char tmp[512]; memset(tmp,0,sizeof(tmp));
        int conv0=str_looks_classic(cpu.x[0]);
        int conv1=cpu.x[1]!=cpu.x[0]&&str_looks_classic(cpu.x[1]);
        if(conv0) str_c2a((unsigned char*)(uintptr_t)cpu.x[0]);
        if(conv1) str_c2a((unsigned char*)(uintptr_t)cpu.x[1]);
        tl_host_call(fn,(long)(uintptr_t)tmp,(long)cpu.x[0],(long)cpu.x[1],(long)cpu.x[2],(long)cpu.x[3],(long)cpu.x[4],NULL,0);
        if(conv0) str_a2c((unsigned char*)(uintptr_t)cpu.x[0]);
        if(conv1) str_a2c((unsigned char*)(uintptr_t)cpu.x[1]);
        if(cpu.x[8]!=0){
            memcpy((void*)(uintptr_t)cpu.x[8],tmp,24);
            str_a2c((unsigned char*)(uintptr_t)cpu.x[8]);
        }
        if(g_trace_imports) fprintf(stderr,"tl-run: sret operator+ %s conv=%d%d -> x8=%#llx\n",name,conv0,conv1,(unsigned long long)cpu.x[8]);
        cpu.x[0]=cpu.x[8]; cpu.pc=strip_pac(cpu.x[30]); return;
    }
    if(strstr(name,"12basic_stringIcNS_11char_traitsIcEENS_9allocatorIcEEE")){
        const char *suf=strstr(name,"EEE")+3; /* after allocator<...> */
        int is_ctor = (suf[0]=='C');
        int is_dtor = (suf[0]=='D');
        int conv_x1 = strstr(suf,"ERKS")!=NULL && cpu.x[1]!=cpu.x[0] && str_obj_ok(cpu.x[1]);
        if(!is_ctor && str_obj_ok(cpu.x[0])){ str_sanity((unsigned char*)(uintptr_t)cpu.x[0],"pre-in",name); str_c2a((unsigned char*)(uintptr_t)cpu.x[0]); }
        if(!is_ctor && conv_x1){ str_sanity((unsigned char*)(uintptr_t)cpu.x[1],"pre-x1",name); str_c2a((unsigned char*)(uintptr_t)cpu.x[1]); }
        long r=tl_host_call(fn,(long)cpu.x[0],(long)cpu.x[1],(long)cpu.x[2],(long)cpu.x[3],(long)cpu.x[4],(long)cpu.x[5],NULL,0);
        if(is_ctor){ if(str_obj_ok(cpu.x[0])) str_a2c((unsigned char*)(uintptr_t)cpu.x[0]); }
        else if(!is_dtor){
            if(str_obj_ok(cpu.x[0])){ str_a2c((unsigned char*)(uintptr_t)cpu.x[0]); str_sanity((unsigned char*)(uintptr_t)cpu.x[0],"post-in",name); }
            if(conv_x1){ str_a2c((unsigned char*)(uintptr_t)cpu.x[1]); str_sanity((unsigned char*)(uintptr_t)cpu.x[1],"post-x1",name); }
            /* at(): reference into SSO buffer sits at this+1 (alternate) vs this+0 (classic) */
            if(!strncmp(suf,"2atEm",5) && (uint64_t)r>cpu.x[0] && (uint64_t)r<cpu.x[0]+24) r--;
        }
        if(g_trace_imports) fprintf(stderr,"tl-run: strcall %s -> %#lx\n",name,r);
        cpu.x[0]=(uint64_t)r; cpu.pc=strip_pac(cpu.x[30]); return;
    }
    uint64_t a[6]; for(int i=0;i<6;i++) a[i]=cpu.x[i];
    uint64_t sbuf[16]={0}; uint64_t *sargs=NULL; long ns=0;
    int fixed=-1;
    if(variadic_fixed(name,&fixed)){
        /* Darwin arm64 variadic: varargs are all on the stack in 8-byte slots */
        for(int i=fixed;i<6;i++) a[i]=guest_stack_slot(cpu.sp,i-fixed);
        int rem=6-fixed; if(rem<0)rem=0;
        for(int i=0;i<8;i++) sbuf[i]=guest_stack_slot(cpu.sp,rem+i);
        sargs=sbuf; ns=8;
        if(g_trace_imports) fprintf(stderr,"tl-run: variadic host call %s fixed=%d args0=%#llx stack0=%#llx\n",name,fixed,(unsigned long long)a[0],(unsigned long long)sbuf[0]);
    } else {
        /* non-variadic: stack args (7th+) live at [sp] on guest stack */
        for(int i=0;i<8;i++) sbuf[i]=guest_stack_slot(cpu.sp,i);
        sargs=sbuf; ns=8;
    }
    if(g_trace_imports&&(!strcmp(name,"_ZdlPvm")||!strcmp(name,"_ZdlPv"))&&cpu.x[0]<0x100000000ULL)
        fprintf(stderr,"tl-run: delete-small ptr=%#llx size=%#llx lr=%#llx pc=%#llx\n",(unsigned long long)cpu.x[0],(unsigned long long)cpu.x[1],(unsigned long long)cpu.x[30],(unsigned long long)g_cur_pc);
    uint64_t ret_pc=cpu.x[30];
    if(g_trace_imports) fprintf(stderr,"tl-run: call %s(%#llx,%#llx,%#llx,%#llx) -> ret %#llx\n",name,(unsigned long long)a[0],(unsigned long long)a[1],(unsigned long long)a[2],(unsigned long long)a[3],(unsigned long long)ret_pc);
    long r=tl_host_call(fn,a[0],a[1],a[2],a[3],a[4],a[5],sargs,ns);
    cpu.x[0]=(uint64_t)r;
    cpu.pc=strip_pac(ret_pc);
}
void* guest_thread_entry(void *a){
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
    drain_tlv_dtors();
    pthread_mutex_lock(&g_threads_lock);
    int should_free=ctx->detached;
    if(should_free) thread_map_remove_locked(ctx);
    pthread_mutex_unlock(&g_threads_lock);
    munmap(stk,stacksz+0x1000);
    void *rv=(void*)(uintptr_t)ctx->retval;
    if(should_free) free(ctx);
    return rv;
}

