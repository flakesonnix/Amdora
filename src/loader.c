#include "tl.h"

/* ---------------- Mach-O loading ---------------- */
typedef struct{ const struct segment_command_64 *cmd; uint64_t fileoff_adjust; } SegInfo;
unsigned char *g_file=NULL; size_t g_filesize=0;
uint64_t g_slice_off=0; /* offset of mach header in file */
const struct mach_header_64 *g_hdr=NULL;
struct segment_command_64 *g_segs[64]; int g_nsegs=0;
uint64_t g_entry_pref=0, g_image_pref_base=0, g_slide=0, g_image_actual=0;
uint64_t g_routines_init_pref=0;
uint32_t g_chained_off=0,g_chained_size=0;
uint32_t g_bind_off=0,g_bind_size=0,g_weak_off=0,g_weak_size=0,g_lazy_off=0,g_lazy_size=0,g_rebase_off=0,g_rebase_size=0;
uint32_t g_symoff=0,g_nsyms=0,g_stroff=0,g_strsize=0;
uint32_t g_indirect_off=0,g_nindirect=0;
struct section_64 *g_sections[1024]; int g_nsections=0;
uint32_t g_exports_off=0,g_exports_size=0;
char *g_rpaths[16]; int g_nrpaths=0;
uint64_t g_dep_inits[512]; int g_ndep_inits=0;
const char* sym_name(uint32_t idx){
    if(idx>=g_nsyms) return "";
    uint32_t strx=*(uint32_t*)(g_file+g_slice_off+g_symoff+ (uint64_t)idx*16);
    if(strx<g_strsize) return (const char*)(g_file+g_slice_off+g_stroff+strx);
    return "";
}
int prot_of(uint32_t p){ int r=0; if(p&VM_PROT_READ)r|=PROT_READ; if(p&VM_PROT_WRITE)r|=PROT_WRITE; if(p&VM_PROT_EXECUTE)r|=PROT_EXEC; return r; }

bool load_file(const char*path){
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

bool map_guest(void){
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

/* ---- exports trie + guest dep image loading ---- */
static const unsigned char* trie_uleb(const unsigned char*p,const unsigned char*end,uint64_t*v){
    uint64_t r=0; int sh=0;
    while(p<end){ unsigned char b=*p++; r|=(uint64_t)(b&0x7F)<<sh; if(!(b&0x80)){ *v=r; return p; } sh+=7; if(sh>63) break; }
    *v=r; return p;
}
static char *g_reexp_names[16384]; static char *g_reexp_imports[16384]; static int g_nreexp=0;
static void resolve_reexports(void){
    for(int i=0;i<g_nreexp;i++){
        if(!g_reexp_names[i]) continue;
        const char *imp=g_reexp_imports[i];
        uint64_t a=guest_sym_lookup(imp);
        if(!a&&imp[0]!='_'){
            char tmp[1024]; snprintf(tmp,sizeof(tmp),"_%s",imp);
            a=guest_sym_lookup(tmp);
        }
        if(!a&&imp[0]=='_') a=guest_sym_lookup(imp+1);
        if(a) guest_sym_add(g_reexp_names[i],a);
    }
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
        prefix[plen]=0;
        if(flags&0x08){ /* REEXPORT: ordinal + import name instead of address.
                           Defer: target image may not be loaded yet. */
            uint64_t ordinal=0; q=trie_uleb(q,end,&ordinal);
            if(g_nreexp<16384){
                g_reexp_names[g_nreexp]=strdup(prefix);
                g_reexp_imports[g_nreexp]=strdup((const char*)q);
                g_nreexp++;
            }
        }
        else if(flags&0x10){ uint64_t stub=0,res=0; q=trie_uleb(q,end,&stub); q=trie_uleb(q,end,&res); addr=stub; guest_sym_add(prefix,image_actual+addr); }
        else { q=trie_uleb(q,end,&addr); guest_sym_add(prefix,image_actual+addr); }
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
void register_exports_current(void){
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
void scan_tlv_image(void){
    uint64_t tmpl_addr=0,tmpl_size=0;
    uint64_t *init_funcs=NULL; int n_init=0;
    for(int si=0;si<g_nsections;si++){
        struct section_64 *sec=g_sections[si];
        if(!strcmp(sec->sectname,"__thread_data")){ tmpl_addr=sec->addr+g_slide; tmpl_size=sec->size; }
        else if(!strcmp(sec->sectname,"__thread_bss")){ tmpl_size+=sec->size; }
        else if(!strcmp(sec->sectname,"__thread_init")){
            n_init=(int)(sec->size/8);
            if(n_init>0){ init_funcs=malloc(n_init*sizeof(uint64_t)); memcpy(init_funcs,(void*)(uintptr_t)(sec->addr+g_slide),n_init*sizeof(uint64_t)); }
        }
    }
    int image_id=g_tlv_image_counter++;
    for(int si=0;si<g_nsections;si++){
        struct section_64 *sec=g_sections[si];
        if(strcmp(sec->sectname,"__thread_vars")) continue;
        uint64_t count=sec->size/24;
        for(uint64_t i=0;i<count && g_ntlv<8192;i++){
            uint64_t desc=sec->addr+g_slide+i*24;
            TlvDesc *rec=&g_tlv[g_ntlv];
            rec->desc_addr=desc; rec->image_id=image_id;
            rec->template_addr=tmpl_addr; rec->template_size=tmpl_size;
            rec->init_funcs=init_funcs; rec->n_init_funcs=n_init;
            rec->key=++g_tlv_key_counter;
            wr_mem(desc+8,(uint64_t)rec->key,8);
            g_ntlv++;
        }
    }
}
int apply_image_binds(void){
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
    uint64_t inits[256]; int ninits;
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
    s->ninits=0;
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
    if(ok) scan_tlv_image();
    if(ok){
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
    }
    if(ok){
        ds->ninits=0;
        if(g_routines_init_pref && ds->ninits<256) ds->inits[ds->ninits++]=g_routines_init_pref;
        for(int si=0;si<g_nsections;si++){
            struct section_64 *sec=g_sections[si];
            uint32_t stype=sec->flags&SECTION_TYPE;
            if(stype==S_INIT_FUNC_OFFSETS){
                uint32_t *arr=(uint32_t*)(uintptr_t)(sec->addr+g_slide);
                for(uint64_t i=0;i<sec->size/4 && ds->ninits<256;i++) ds->inits[ds->ninits++]=g_image_actual+arr[i];
            } else if(stype==S_MOD_INIT_FUNC_POINTERS){
                uint64_t *arr=(uint64_t*)(uintptr_t)(sec->addr+g_slide);
                for(uint64_t i=0;i<sec->size/8 && ds->ninits<256;i++) if(arr[i]) ds->inits[ds->ninits++]=arr[i];
            }
        }
    }
    if(getenv("TL_DEBUG_INITS")) fprintf(stderr,"DEBUG dep binds ok=%d\n",ok);
    snap_restore(&main_snap);
    return ok;
}
static int is_system_libname(const char*n){
    return strstr(n,"libSDL2")||strstr(n,"libSDL3")||strstr(n,"/usr/lib/libSystem")||strstr(n,"/usr/lib/libobjc")||strstr(n,"/System/Library/Frameworks/")||strstr(n,"/usr/lib/libc++")||strstr(n,"/usr/lib/libgcc")||!strcmp(n,"libSystem.B.dylib");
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
            if((p1=strstr(rp,"@executable_path"))) { char tmp[4096]; snprintf(tmp,sizeof(tmp),"%.*s%s%s",(int)(p1-rp),rp,exec_dir,p1+strlen("@executable_path")); snprintf(rp,sizeof(rp),"%s",tmp); }
            if((p1=strstr(rp,"@loader_path"))) { char tmp[4096]; snprintf(tmp,sizeof(tmp),"%.*s%s%s",(int)(p1-rp),rp,loader_dir,p1+strlen("@loader_path")); snprintf(rp,sizeof(rp),"%s",tmp); }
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
void load_guest_deps(const char*exec_path){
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
    resolve_reexports();
    for(int i=0;i<g_nsnaps;i++) dep_phase2(dep_snaps[i]);
    /* dependencies-first: reverse load order */
    for(int i=g_nsnaps-1;i>=0;i--){
        for(int j=0;j<dep_snaps[i]->ninits && g_ndep_inits<512;j++) g_dep_inits[g_ndep_inits++]=dep_snaps[i]->inits[j];
    }
    for(int i=0;i<g_nsnaps;i++) free(dep_snaps[i]);
    #undef PUSH_DEP
    for(int i=0;i<nq;i++){ free(queue[i].install); free(queue[i].loader_dir); }
    free(queue);
    for(int i=0;i<nloaded;i++) free(loaded[i]);
}

/* ---- runtime guest image loading for dlopen intercepts (hostcall.c) ---- */
static int rt_recurse(const char *path, LoaderSnap **snaps, int *pn,
                      char **visited, int *nv, int depth, int capture_first, char *exec_dir, char *root){
    if(depth>6 || *pn>=32 || *nv>=32) return 0;
    char rp[4096];
    const char *key = realpath(path,rp)?rp:path;
    for(int i=0;i<*nv;i++) if(!strcmp(visited[i],key)) return 1; /* already in this load closure */
    visited[(*nv)++]=strdup(key);
    int before=g_nlibs;
    LoaderSnap *ds;
    if(capture_first){
        g_dl_capture=NULL; g_dl_capture_n=0; g_dl_capture_cap=0; g_dl_capture_on=1;
        ds=dep_phase1(path);
        g_dl_capture_on=0;
        if(getenv("TL_TRACE_DL")) fprintf(stderr,"tl-run: dlopen guest-load %s actual=%#llx syms(captured)=%d\n",path,ds?(unsigned long long)ds->image_actual:0,g_dl_capture_n);
    } else ds=dep_phase1(path);
    if(!ds) return 0;
    snaps[(*pn)++]=ds;
    char depdir[4096]; path_dirname(path,depdir,sizeof(depdir));
    for(int j=before;j<ds->nlibs;j++){
        if(is_system_libname(ds->libs[j])) continue;
        char *cand=find_guest_lib(ds->libs[j],depdir,exec_dir,root);
        if(cand){ rt_recurse(cand,snaps,pn,visited,nv,depth+1,0,exec_dir,root); free(cand); }
    }
    return 1;
}
uint64_t guest_load_image_at_runtime(const char *path){
    if(!path) return 0;
    char exec_dir[4096]; path_dirname(g_guest_exec_path?g_guest_exec_path:path,exec_dir,sizeof(exec_dir));
    char root[4096]; snprintf(root,sizeof(root),"%s/../..",exec_dir);
    LoaderSnap *snaps[32]; int nsnaps=0;
    char *visited[32]; int nvis=0;
    if(!rt_recurse(path,snaps,&nsnaps,visited,&nvis,0,1,exec_dir,root)) return 0;
    resolve_reexports();
    uint64_t actual=snaps[0]->image_actual;
    for(int i=nsnaps-1;i>=0;i--){
        if(!dep_phase2(snaps[i])){
            fprintf(stderr,"tl-run: dlopen: binds failed for %s\n",path);
            return 0;
        }
    }
    /* snaps are intentionally leaked: guest mappings/exports persist for process life */
    for(int i=nsnaps-1;i>=0;i--){
        for(int j=0;j<snaps[i]->ninits;j++){
            int64_t rc=run_guest_fn2(snaps[i]->inits[j],0,0);
            (void)rc;
        }
    }
    return actual;
}
