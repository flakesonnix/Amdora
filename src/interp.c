#include "tl.h"

/* ---------------- CPU ---------------- */
_Thread_local Cpu cpu;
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
int run_interp(void){
    uint64_t steps=0;
    struct sigaction sa; memset(&sa,0,sizeof(sa)); sa.sa_sigaction=fault_handler; sa.sa_flags=SA_SIGINFO|SA_ONSTACK;
    sigaction(SIGSEGV,&sa,NULL); sigaction(SIGBUS,&sa,NULL);
    while(1){
        if(cpu.pc==0) break;
        if(!in_regions(cpu.pc,4)){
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
            {
                const char *near_name=NULL; uint64_t near_diff=~0ULL; uint64_t near_addr=0;
                pthread_mutex_lock(&g_imports_lock);
                for(int i=0;i<g_nimports;i++){ uint64_t fa=(uint64_t)(uintptr_t)g_imports[i].fn; if(fa&&fa<=cpu.pc&&cpu.pc-fa<near_diff){ near_diff=cpu.pc-fa; near_name=g_imports[i].name; near_addr=fa; } }
                pthread_mutex_unlock(&g_imports_lock);
                fprintf(stderr,"tl-run: pc=%#llx is not in guest memory (bad jump / unsupported host callback) lr=%#llx x16=%#llx x17=%#llx nearest_import=%s+%#llx (%#llx)\n",(unsigned long long)cpu.pc,(unsigned long long)cpu.x[30],(unsigned long long)cpu.x[16],(unsigned long long)cpu.x[17],near_name?near_name:"?",(unsigned long long)near_diff,(unsigned long long)near_addr);
            }
            return 126;
        }
        steps++;
        if(g_max_steps && steps>g_max_steps){ fprintf(stderr,"tl-run: TL_MAX_STEPS exceeded at pc=%#llx\n",(unsigned long long)cpu.pc); return 124; }
        if((steps&0x7FFFFF)==0 && steps>0 && getenv("TL_TRACE_SPIN")){ fprintf(stderr,"spin steps=%llu pc=%#llx x0=%#llx x1=%#llx x8=%#llx x9=%#llx x10=%#llx x19=%#llx x20=%#llx x21=%#llx x24=%#llx x27=%#llx x30=%#llx\n",(unsigned long long)steps,(unsigned long long)cpu.pc,(unsigned long long)cpu.x[0],(unsigned long long)cpu.x[1],(unsigned long long)cpu.x[8],(unsigned long long)cpu.x[9],(unsigned long long)cpu.x[10],(unsigned long long)cpu.x[19],(unsigned long long)cpu.x[20],(unsigned long long)cpu.x[21],(unsigned long long)cpu.x[24],(unsigned long long)cpu.x[27],(unsigned long long)cpu.x[30]); fflush(stderr); }
        g_cur_pc=cpu.pc;
        uint32_t insn=(uint32_t)rd_mem(cpu.pc,4);
        if(g_trace) fprintf(stderr,"pc=%#llx insn=%08x x0=%#llx x1=%#llx x8=%#llx x9=%#llx x16=%#llx x30=%#llx sp=%#llx v0lo=%#llx v0hi=%#llx v1lo=%#llx v2lo=%#llx\n",(unsigned long long)cpu.pc,insn,(unsigned long long)cpu.x[0],(unsigned long long)cpu.x[1],(unsigned long long)cpu.x[8],(unsigned long long)cpu.x[9],(unsigned long long)cpu.x[16],(unsigned long long)cpu.x[30],(unsigned long long)cpu.sp,(unsigned long long)cpu.v[0][0],(unsigned long long)cpu.v[0][1],(unsigned long long)cpu.v[1][0],(unsigned long long)cpu.v[2][0]);
        uint64_t pc=cpu.pc, next=pc+4;
        int sf3123 = (insn>>31)&1; (void)sf3123;
        /* HINT / barriers / PAC hint-space (incl. BTI): no-op */
        if((insn&0xFFFFF000)==0xD5032000 || (insn&0xFFFFF000)==0xD5033000){ cpu.pc=next; continue; }
        /* MRS/MSR/SYS: MRS returns 0 (or TCB for TPIDR_EL0), MSR ignored */
        if((insn&0xFFC00000)==0xD5000000){
            if((insn>>21)&1){ /* MRS */
                uint64_t val=0;
                if((insn&0xFFFFFFE0)==0xD53BD040){ if(!tl_tcb_ptr) tl_tcb_ptr=calloc(1,4096); val=(uint64_t)(uintptr_t)tl_tcb_ptr; }
                set_reg(insn&31,1,0,val);
            }
            cpu.pc=next; continue;
        }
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
                    else if(opc==17) res= U? (av==bv?em:0) : (((av&bv)!=0)?em:0); /* CMEQ (U) / CMTST (!U) */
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
            if(cmode==15 && ((insn>>10)&1)){
                /* FMOV (vector, immediate): op0/b11=0 -> FP32 lanes, op1/b11=0 -> FP64 (.2d), op0/b11=1 -> FP16 lanes */
                static const int Etab[8]={1,2,3,4,-3,-2,-1,0};
                double v=ldexp(1.0+((imm8)&15)/16.0, Etab[(imm8>>4)&7]);
                if((imm8>>7)&1) v=-v;
                int b11=(insn>>11)&1;
                if(op && !b11){ uint64_t bits; memcpy(&bits,&v,8); r=(unsigned __int128)bits|((unsigned __int128)bits<<64); set_v128(rd,r); cpu.pc=next; continue; }
                if(!op && !b11){ float fv=(float)v; uint32_t bits; memcpy(&bits,&fv,4);
                    for(int i=0;i<total/4;i++) r=set_elem(r,i,4,bits); set_v128(rd,r); cpu.pc=next; continue; }
                if(!op && b11){ float fv=(float)v; uint32_t fb; memcpy(&fb,&fv,4);
                    uint32_t sign=(fb>>16)&0x8000u; int e=((int)((fb>>23)&0xff))-127+15; uint32_t frac=(fb>>13)&0x3ffu;
                    uint16_t hb=(uint16_t)(sign|((uint32_t)e<<10)|frac);
                    for(int i=0;i<total/2;i++) r=set_elem(r,i,2,hb); set_v128(rd,r); cpu.pc=next; continue; }
            }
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
            int bytes=(size==0&&(opc>>1)==1)?16:(1<<size);
            if(is_unsigned){ uint32_t imm12=(insn>>10)&0xFFF; addr=base+(((uint64_t)imm12)<<(bytes==16?4:size)); }
            else if((insn>>21)&1){ /* register-offset form */
                if(((insn>>10)&3)!=2) goto undef;
                int rm=(insn>>16)&31, opt=(insn>>13)&7, S=(insn>>12)&1;
                uint64_t rv= rm==31?0:cpu.x[rm];
                switch(opt){ case 2: rv=(uint32_t)rv; break; case 3: break; case 6: rv=(uint64_t)(int64_t)(int32_t)rv; break; case 7: break; default: goto undef; }
                int sh=0; if(S) sh= bytes==16?4:bytes==8?3:bytes==4?2:bytes==2?1:0;
                addr=base+(rv<<sh);
            }
            else { off=sext((insn>>12)&0x1FF,9); addr= (mode==1)? base : base+off; }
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
                    if(ok) __atomic_fetch_add(&g_store_gen,1,__ATOMIC_RELAXED);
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
        fprintf(stderr,"tl-run: unsupported instruction %08x at pc=%#llx (x0=%#llx x1=%#llx sp=%#llx lr=%#llx x19=%#llx x20=%#llx)\n",insn,(unsigned long long)pc,(unsigned long long)cpu.x[0],(unsigned long long)cpu.x[1],(unsigned long long)cpu.sp,(unsigned long long)cpu.x[30],(unsigned long long)cpu.x[19],(unsigned long long)cpu.x[20]);
        return 126;
    }
    return (int)(cpu.x[0]&0xFF);
}

