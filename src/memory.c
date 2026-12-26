#include "tl.h"

/* ---------------- utilities ---------------- */

bool g_trace=false, g_trace_imports=false;

uint64_t g_max_steps=0;



_Thread_local sigjmp_buf g_fault_jb; _Thread_local volatile sig_atomic_t g_fault_armed=0;

_Thread_local uint64_t g_fault_addr=0;

void fault_handler(int sig,siginfo_t*info,void*ctx){

    (void)ctx; if(g_fault_armed){ g_fault_addr=(uint64_t)info->si_addr; siglongjmp(g_fault_jb, sig); }

    _exit(128+sig);

}



/* ---------------- guest memory regions ---------------- */

Region g_regions[MAX_REGIONS]; int g_nregions=0;

pthread_mutex_t g_regions_lock = PTHREAD_MUTEX_INITIALIZER;

void add_region(uint64_t lo,uint64_t hi){

    if(hi<=lo) return;

    pthread_mutex_lock(&g_regions_lock);

    /* find insertion point, merge overlapping/adjacent */

    int i=0;

    while(i<g_nregions && g_regions[i].hi<lo) i++;

    if(i<g_nregions && g_regions[i].lo<=hi){

        /* overlap or adjacency with region i (and possibly following) */

        if(lo<g_regions[i].lo) g_regions[i].lo=lo;

        if(hi>g_regions[i].hi) g_regions[i].hi=hi;

        while(i+1<g_nregions && g_regions[i+1].lo<=g_regions[i].hi){

            if(g_regions[i+1].hi>g_regions[i].hi) g_regions[i].hi=g_regions[i+1].hi;

            memmove(&g_regions[i+1],&g_regions[i+2],(g_nregions-i-2)*sizeof(Region));

            g_nregions--;

        }

        pthread_mutex_unlock(&g_regions_lock);

        return;

    }

    if(g_nregions>=MAX_REGIONS){

        pthread_mutex_unlock(&g_regions_lock);

        fprintf(stderr,"tl-run: guest region registry full (%d regions) at %#llx\n",MAX_REGIONS,(unsigned long long)lo);

        exit(126);

    }

    memmove(&g_regions[i+1],&g_regions[i],(g_nregions-i)*sizeof(Region));

    g_regions[i].lo=lo; g_regions[i].hi=hi; g_nregions++;

    pthread_mutex_unlock(&g_regions_lock);

}

void remove_region_range(uint64_t lo,uint64_t hi){

    pthread_mutex_lock(&g_regions_lock);

    for(int i=0;i<g_nregions;i++){

        if(g_regions[i].hi<=lo||g_regions[i].lo>=hi) continue;

        if(g_regions[i].lo<lo && g_regions[i].hi>hi){

            /* split: keep left part, insert right part after (rare) */

            if(g_nregions<MAX_REGIONS){

                memmove(&g_regions[i+2],&g_regions[i+1],(g_nregions-i-1)*sizeof(Region));

                g_regions[i+1].lo=hi; g_regions[i+1].hi=g_regions[i].hi;

                g_regions[i].hi=lo;

                g_nregions++;

            } else { g_regions[i].hi=lo; }

            break;

        }

        if(g_regions[i].lo<lo) g_regions[i].hi=lo;

        else if(g_regions[i].hi>hi) g_regions[i].lo=hi;

        else { g_regions[i].hi=g_regions[i].lo; } /* tombstone (empty, keeps sort) */

    }

    pthread_mutex_unlock(&g_regions_lock);

}

bool in_regions(uint64_t a,uint64_t sz){

    int lo_i=0, hi_i=g_nregions-1, cand=-1;

    while(lo_i<=hi_i){

        int mid=lo_i+(hi_i-lo_i)/2;

        if(g_regions[mid].lo<=a){ cand=mid; lo_i=mid+1; }

        else hi_i=mid-1;

    }

    if(cand<0) return false;

    uint64_t end=a+sz;

    return end>=a && end<=g_regions[cand].hi;

}

/* guest memory access. Validated fast-path for our mappings; other pointers (e.g. host

 * malloc results handed back to the guest) are attempted and recovered via SIGSEGV jmp. */

_Thread_local uint64_t g_cur_pc=0;

uint64_t rd_mem(uint64_t addr,int size){ /* size 1,2,4,8 */

    uint64_t v=0;

    if(in_regions(addr,(uint64_t)size)){ memcpy(&v,(void*)(uintptr_t)addr,size); return v; }

    if(sigsetjmp(g_fault_jb,1)){ fprintf(stderr,"tl-run: guest memory fault reading %#llx at pc=%#llx\n",(unsigned long long)g_fault_addr,(unsigned long long)g_cur_pc); exit(139); }

    g_fault_armed=1; memcpy(&v,(void*)(uintptr_t)addr,size); g_fault_armed=0; return v;

}

uint64_t g_store_gen=0;

void wr_mem(uint64_t addr,uint64_t v,int size){

    __atomic_fetch_add(&g_store_gen,1,__ATOMIC_RELAXED);

    if(in_regions(addr,(uint64_t)size)){ memcpy((void*)(uintptr_t)addr,&v,size); return; }

    if(sigsetjmp(g_fault_jb,1)){ fprintf(stderr,"tl-run: guest memory fault writing %#llx at pc=%#llx\n",(unsigned long long)g_fault_addr,(unsigned long long)g_cur_pc); exit(139); }

    g_fault_armed=1; memcpy((void*)(uintptr_t)addr,&v,size); g_fault_armed=0;

}



uint64_t strip_pac_impl(uint64_t a){ uint64_t b=a&0x0000FFFFFFFFFFFFULL; return in_regions(b,1)?b:a; }
