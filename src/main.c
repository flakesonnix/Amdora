#include "tl.h"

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
    scan_tlv_image();
    for(int si=0;si<g_nsections;si++){
        struct section_64 *sec=g_sections[si];
        if(!strcmp(sec->sectname,"__objc_catlist")){
            uint64_t *arr=(uint64_t*)(uintptr_t)(sec->addr+g_slide);
            for(uint64_t i=0;i<sec->size/8;i++) if(arr[i]) guest_category_register(arr[i]);
        }
        if(strncmp(sec->sectname,"__objc_classlist",16)==0){
            uint64_t *arr=(uint64_t*)(uintptr_t)(sec->addr+g_slide);
            for(uint64_t i=0;i<sec->size/8;i++) if(arr[i]) guest_class_register(arr[i]);
        }
    }
    guest_patch_image_ivars();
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
        if(rc>=0 && cpu.pc==0){ drain_atexit_filtered(0); drain_tlv_dtors(); }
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
