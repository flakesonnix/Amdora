//! Slice 98 — global state design for the whole translator.
//!
//! Scope: every mutable global defined in (or declared for)
//! `src/memory.c`, `src/loader.c`, `src/hostcall.c`, `src/interp.c`,
//! `src/main.c` (declarations in `src/tl.h`). This slice declares the
//! Rust storage only; the algorithms that mutate it live in their own
//! slices (regions: 56, loader snapshot: 45, MRS/TCB: 54, ...).
//! std only. No other file is touched by this slice.
//!
//! ---------------------------------------------------------------------------
//! C GLOBALS INVENTORY (definition site -> Rust replacement below)
//! ---------------------------------------------------------------------------
//!
//! memory.c
//!   g_trace, g_trace_imports            (memory.c:5, bool, plain writes in
//!                                        main.c:104-105, read per-insn/per-call)
//!                                       -> TRACE / TRACE_IMPORTS: AtomicBool
//!   g_max_steps                         (memory.c:7, u64, set from env
//!                                        main.c:106, read every step)
//!                                       -> MAX_STEPS: AtomicU64
//!   g_store_gen                         (memory.c:165, u64, already atomic:
//!                                        fetch_add RELAXED in wr_mem:169 and
//!                                        atomic insns interp.c:864/886/967;
//!                                        load RELAXED interp.c:858)
//!                                       -> STORE_GEN: AtomicU64 (Relaxed)
//!   g_fault_jb / g_fault_armed /
//!   g_fault_addr                        (memory.c:11-13, _Thread_local
//!                                        sigjmp_buf / volatile sig_atomic_t /
//!                                        u64; written by rd/wr_mem slow path,
//!                                        read by the SIGSEGV handler :15-21)
//!                                       -> FAULT_JB / FAULT_ARMED /
//!                                          FAULT_ADDR thread_local! Cells
//!   g_cur_pc                            (memory.c:151, _Thread_local u64,
//!                                        written per insn interp.c:105)
//!                                       -> CUR_PC thread_local! Cell<u64>
//!   g_regions[MAX_REGIONS=65536] +
//!   g_nregions + g_regions_lock         (memory.c:27-29; add/remove lock,
//!                                        but in_regions :125-145 reads the
//!                                        table and count UNLOCKED -- the
//!                                        known race slices 54/56 flag)
//!                                       -> REGIONS: OnceLock<RwLock<
//!                                          RegionRegistry>> (read lock in
//!                                          in_regions, write in add/remove;
//!                                          tombstones kept lo==hi, live
//!                                          count folded into the struct as
//!                                          in slice 56, never a 2nd global)
//!
//! loader.c (the single "active image" set, swapped wholesale by
//! LoaderSnap save/restore at loader.c:406-432; slice 45)
//!   g_file/g_filesize/g_slice_off/g_hdr (loader.c:5-7; g_file is a malloc'd
//!                                        buffer never freed, g_hdr and the
//!                                        g_segs/g_sections pointers point
//!                                        INTO it and survive snapshot swaps)
//!   g_segs[64]/g_nsegs                  (loader.c:8)
//!   g_entry_pref, g_image_pref_base,
//!   g_slide, g_image_actual,
//!   g_routines_init_pref                (loader.c:9-10)
//!   g_chained_off/size, g_bind_*, g_weak_*, g_lazy_*, g_rebase_*
//!                                       (loader.c:11-12, all u32)
//!   g_symoff/g_nsyms/g_stroff/g_strsize (loader.c:13)
//!   g_indirect_off/g_nindirect          (loader.c:14)
//!   g_sections[1024]/g_nsections        (loader.c:15)
//!   g_exports_off/g_exports_size        (loader.c:16)
//!   g_rpaths[16]/g_nrpaths              (loader.c:17, strdup'd strings)
//!   g_libs[32]/g_nlibs                  (storage hostcall.c:19, loader-owned:
//!                                        filled by load_file, read by
//!                                        load_guest_deps and by
//!                                        resolve_symbol's lib tier)
//!   g_libhandles[32]                    (storage hostcall.c:67; parallel to
//!                                        g_libs, lazily dlopen'd by index in
//!                                        resolve_symbol hostcall.c:122)
//!                                       -> ONE static LOADER:
//!                                          OnceLock<Mutex<LoaderImage>>
//!                                          holding every field above, with
//!                                          counts replaced by Vec lengths,
//!                                          g_filesize derived from the
//!                                          buffer length, segment/section
//!                                          POINTERS replaced by owned
//!                                          copies, and the file buffer held
//!                                          as Arc<[u8]> so a snapshot clone
//!                                          shares the bytes exactly like
//!                                          C's shallow pointer copy.
//!   g_dep_inits[512]/g_ndep_inits       (loader.c:18; NOT in LoaderSnap --
//!                                        assembled in reverse dep order at
//!                                        loader.c:572-574 after all phase2s,
//!                                        copied out by main.c:168)
//!                                       -> DEP_INITS: OnceLock<Mutex<
//!                                          DepInitList>> (separate from
//!                                          LOADER so snapshot swaps never
//!                                          touch it; per-dep LoaderSnap
//!                                          .inits[256] stays caller-owned)
//!   g_reexp_names[16384] +
//!   g_reexp_imports[16384] + g_nreexp   (loader.c:286, file-static; REEXPORT
//!                                        trie nodes deferred in trie_walk
//!                                        :310-317, resolved by
//!                                        resolve_reexports :287-299 after
//!                                        every phase1 batch; never cleared,
//!                                        re-scanned per dlopen)
//!                                       -> REEXPORTS: OnceLock<Mutex<
//!                                          Vec<Reexport>>> capped 16384
//!
//! hostcall.c
//!   g_imports[MAX_IMPORTS=200000] +
//!   g_nimports + g_imports_lock         (hostcall.c:4,18; Import{name,fn,
//!                                        warned} tl.h:69 -- `warned` is only
//!                                        ever written 0 in C; fn is a host
//!                                        or guest address as usize here)
//!   g_libsystem                         (hostcall.c:5, lazy dlopen inside
//!                                        resolve_symbol, retried while NULL)
//!   sdl2h/sdl3h/sdl_tried               (hostcall.c:80, function-local
//!                                        statics inside resolve_symbol,
//!                                        touched only under g_imports_lock)
//!                                       -> IMPORTS: OnceLock<Mutex<
//!                                          ImportRegistry>> with libsystem/
//!                                          sdl handles folded in (same lock
//!                                          discipline, no extra atomics)
//!   g_guest_syms[MAX_GUEST_SYMS=200000]
//!   + g_nguest_syms + g_guest_hash[262144] (i32 slots, -1 empty)
//!   + g_guest_hash_init                 (hostcall.c:21-24; FNV-1a open
//!                                        addressing, linear probe <=1024,
//!                                        first-wins, addr 0 never inserted;
//!                                        NO lock in C, lazy memset -1 on
//!                                        first lookup/add :32,:53)
//!   g_dl_capture/g_dl_capture_n/_cap/
//!   g_dl_capture_on                     (hostcall.c:41; armed by loader
//!                                        rt_recurse around dep_phase1,
//!                                        stolen by the dlopen handler
//!                                        hostcall.c:2047-2048 via pointer
//!                                        hand-off + manual reset)
//!                                       -> GUEST_SYMS: OnceLock<Mutex<
//!                                          GuestSymRegistry>> keeping the
//!                                          exact hash/probe/first-wins
//!                                          semantics (register_exports_current
//!                                          iterates the syms Vec by index,
//!                                          so it must stay a Vec, not a
//!                                          HashMap) with capture folded in
//!                                          as Vec + bool (take via
//!                                          mem::take replaces the steal)
//!   g_tlv[8192] + g_ntlv +
//!   g_tlv_key_counter + g_tlv_image_counter
//!                                       (hostcall.c:29; filled unlocked by
//!                                        scan_tlv_image loader.c:354-382:
//!                                        image_id = counter++ per image,
//!                                        key = ++counter per descriptor,
//!                                        init_funcs is one malloc'd array
//!                                        SHARED by all of an image's descs;
//!                                        read by linear scan in
//!                                        tl_tlv_bootstrap_impl :1444)
//!                                       -> TLV: OnceLock<Mutex<TlvRegistry>>
//!                                          with Arc<[u64]> init_funcs
//!   tl_tcb_ptr                          (hostcall.c:30, _Thread_local;
//!                                        lazy calloc(1,4096) on MRS
//!                                        TPIDR_EL0, never freed/registered)
//!                                       -> TL_TCB_PTR thread_local! Cell
//!   g_libhandles[32]                    (see g_libs above -> LOADER field)
//!   g_guest_exec_path                   (hostcall.c:68; strdup'd realpath
//!                                        set main.c:111, raw pointer handed
//!                                        to guest by NSGetExecutablePath /
//!                                        dyld_get_image_name / proc_pidpath)
//!                                       -> GUEST_EXEC_PATH:
//!                                          OnceLock<CString> (set once;
//!                                          heap buffer address is stable
//!                                          for the guest pointer)
//!   g_guest_image_actual                (hostcall.c:69; mirror of main
//!                                        image's g_image_actual set at
//!                                        main.c:112, read lock-free by
//!                                        dyld_get_image_header / dlsym
//!                                        main-handle check)
//!                                       -> GUEST_IMAGE_ACTUAL: AtomicU64
//!                                          (kept as the C mirror; updated
//!                                          at the same main.c:112 site;
//!                                          runtime dlopen images do NOT
//!                                          update it, as in C)
//!   g_dep_images_count                  (hostcall.c:70; incremented in
//!                                        dep_phase1, read by
//!                                        dyld_image_count on any thread)
//!                                       -> DEP_IMAGES_COUNT: AtomicU64
//!   g_threads (ThreadCtx list) +
//!   g_threads_lock                      (hostcall.c:226-227; ThreadCtx
//!                                        :220-225 malloc'd, inserted pre-
//!                                        create, host field written post-
//!                                        create under lock, retval written
//!                                        unlocked by the owning thread,
//!                                        freed by joiner or by self if
//!                                        detached :2208-2217)
//!                                       -> THREADS: OnceLock<Mutex<
//!                                          Vec<Arc<ThreadCtx>>>>;
//!                                          Arc replaces malloc/free, host/
//!                                          retval/detached become atomics
//!   p_* ObjC runtime fn pointers (~20)
//!   + objc_rt_ready/objc_rt_tried       (hostcall.c:238-277,286; lazy
//!                                        dlopen+dlsym in objc_rt_init,
//!                                        tried-once latch, ready requires
//!                                        sel_registerName+object_getClass+
//!                                        class_getInstanceMethod+
//!                                        method_getTypeEncoding+
//!                                        NSGetSizeAndAlignment)
//!                                       -> OBJC_RT: OnceLock<ObjcRuntime>
//!                                          (Option<usize> per symbol;
//!                                          get_or_init initializer is the
//!                                          port of objc_rt_init, run once)
//!   g_gclasses[8192]/g_ngclasses        (hostcall.c:353, GuestClassReg
//!                                        {name,klass}, no lock, dedup by
//!                                        klass, linear lookup by name)
//!   g_gcats[4096]/g_ngcats              (hostcall.c:370, GuestCategory
//!                                        {cls,inst_ml,class_ml}, no lock)
//!                                       -> GUEST_CLASSES /
//!                                          GUEST_CATEGORIES: OnceLock<
//!                                          Mutex<Vec<...>>> (iterate over a
//!                                          cloned snapshot, never hold the
//!                                          guard across rd_mem walks)
//!   tl_guestcall_sp_cursor + g_imp_stack(_Thread_local, hostcall.c:463-464;
//!                                        lazy 8MiB mmap + add_region once
//!                                        per thread, cursor bump-allocates
//!                                        128KiB frames for guest IMP calls)
//!                                       -> IMP_STACK /
//!                                          GUESTCALL_SP_CURSOR Cell TLS
//!   tl_proxy_class + tl_proxy_ivar      (hostcall.c:511-512; lazy, retryable
//!                                        failure, built by
//!                                        tl_proxy_ensure_class)
//!                                       -> PROXY_CLASS: OnceLock<Mutex<
//!                                          ProxyClassCache>> (Option fields
//!                                          keep failure retryable)
//!   tl_proxies[4096]/tl_nproxies        (hostcall.c:544-545, {guest,proxy}
//!                                        linear cache, NO lock; at cap the
//!                                        new proxy is returned uncached)
//!                                       -> PROXIES: OnceLock<Mutex<
//!                                          Vec<ProxyEnt>>> (Vec keeps the
//!                                          cap/uncached-return semantics)
//!   tl_mirrors[1024]/tl_nmirrors        (hostcall.c:551, {gklass,mclass}
//!                                        linear cache, NO lock in C;
//!                                        creation RECURSES into the
//!                                        superclass before inserting self
//!                                        :583-642, so the lock must never
//!                                        be held across creation)
//!                                       -> MIRRORS: OnceLock<Mutex<
//!                                          Vec<MirrorEnt>>> with a
//!                                          check-create-insert protocol
//!   g_atexit_list + g_atexit_lock       (hostcall.c:1392-1393; LIFO push,
//!                                        drain_atexit_filtered unlinks the
//!                                        first dso match ANYWHERE in the
//!                                        list under lock, then runs the
//!                                        handler UNLOCKED :1418-1432)
//!                                       -> ATEXIT_LIST: OnceLock<Mutex<
//!                                          AtexitRegistry>> (Vec as stack;
//!                                          pop_filtered scans from the top)
//!   g_handler_stack (_Thread_local)     (hostcall.c:1394; lazy 8MiB mmap +
//!                                        add_region, top used by
//!                                        run_guest_fn2 for atexit/qsort/
//!                                        once/TLV-init guest calls)
//!                                       -> HANDLER_STACK Cell<usize> TLS
//!   tls_qsort_compar                    (hostcall.c:1433, _Thread_local;
//!                                        guest comparator fn for the host
//!                                        qsort thunk)
//!                                       -> TLS_QSORT_COMPAR Cell<u64> TLS
//!   g_pthread_once_lock + tl_once_depth (hostcall.c:1437-1438; the lock is
//!                                        HELD ACROSS the guest handler in
//!                                        the pthread_once branch, depth
//!                                        TLS makes nested same-thread
//!                                        pthread_once re-enter without
//!                                        re-locking; __call_once branch
//!                                        always locks -- nested __call_once
//!                                        deadlocks in C, preserved)
//!   once_shadow[1024]/nshadow           (hostcall.c:1758-1759, function-
//!     once2_shadow[1024]/nshadow2         local statics :1741-1742; shadow
//!                                        done-state per control word,
//!                                        inserted only under the once lock,
//!                                        silently dropped at cap)
//!                                       -> ONCE_SHADOW / ONCE2_SHADOW:
//!                                          OnceLock<OnceShadowRegistry>
//!                                          over UnsafeCell (data guarded
//!                                          LOGICALLY by PTHREAD_ONCE_LOCK,
//!                                          not by its own mutex -- a
//!                                          Mutex<data> held across the
//!                                          handler would self-deadlock the
//!                                          depth>0 nested path)
//!   tlv_blocks + tlv_blocks_cap         (hostcall.c:1439-1440, _Thread_local
//!                                        void** indexed by image_id, grown
//!                                        by realloc; blocks are mmap'd
//!                                        guest regions, never freed)
//!                                       -> TLV_BLOCKS thread_local!
//!                                          RefCell<Vec<usize>> (0 = none)
//!   tls_tlv_dtors/ndtors/cap            (hostcall.c:1467-1468, _Thread_local
//!                                        LIFO stack, drained at thread exit
//!                                        with handlers run unborrowed)
//!                                       -> TLS_TLV_DTORS thread_local!
//!                                          RefCell<Vec<TlvDtor>>
//!   g_dl_images (DlImg list) +
//!   g_dl_lock                           (hostcall.c:1477-1478; DlImg
//!                                        {realpath,handle=actual|1,syms
//!                                        stolen capture,refcount,next};
//!                                        dl_find_handle returns a RAW
//!                                        pointer read unlocked after
//!                                        :1544-1550 -- safe in C only
//!                                        because images are never removed)
//!                                       -> DL_IMAGES: OnceLock<Mutex<
//!                                          Vec<Arc<DlImg>>>>; find returns
//!                                          an Arc clone, syms/handle are
//!                                          immutable after publish,
//!                                          refcount is AtomicU32
//!   g_dl_error[512] (_Thread_local)     (hostcall.c:1479; written on dlopen/
//!                                        dlsym failure, handed to guest by
//!                                        dlerror then cleared :2064-2068)
//!                                       -> DL_ERROR thread_local!
//!                                          RefCell<[u8;512]> (TLS storage
//!                                          address is stable, so the guest
//!                                          pointer stays valid)
//!   tl_resolve_dispatch_f cache[8]      (hostcall.c:1626-1627, function-
//!                                        local statics, no lock; name
//!                                        POINTERS stored, call sites pass
//!                                        string literals)
//!                                       -> DISPATCH_F_CACHE: OnceLock<
//!                                          Mutex<Vec<(String,usize)>>> cap 8
//!   readdir dmap/dnmap/dcap/dlock       (hostcall.c:1890-1892, function-
//!                                        local statics; DIR* -> translated
//!                                        dirent buf, lock held only for
//!                                        lookup/alloc, buf written after
//!                                        unlock and pointer handed to guest)
//!                                       -> DIR_BUFS: OnceLock<Mutex<
//!                                          Vec<(usize, Box<[u8;600]>)>>>
//!                                          (key = DIR* as usize; Box keeps
//!                                          handed-out buffers address-stable)
//!
//! interp.c
//!   cpu                                 (interp.c:4, _Thread_local Cpu
//!                                        tl.h:61; saved/restored BY VALUE
//!                                        (memcpy) around every nested guest
//!                                        call in hostcall.c)
//!                                       -> CPU thread_local! RefCell<Cpu>
//!                                          RULE: borrows are short -- clone
//!                                          the Copy Cpu out, drop the
//!                                          borrow, run_interp, restore;
//!                                          never hold a borrow across
//!                                          run_interp/dispatch (reentrant)
//!   tls_res_addr/tls_res_gen            (interp.c:821, function-local
//!                                        _Thread_local; exclusive-monitor
//!                                        reservation: addr + STORE_GEN
//!                                        snapshot at LDXR, checked at STXR)
//!                                       -> TLS_RES_ADDR / TLS_RES_GEN Cells
//!   atomic_lock                         (interp.c:822, function-local
//!                                        pthread mutex; serializes CASP and
//!                                        the STXR check+store, held across
//!                                        a sigsetjmp-guarded memcpy with an
//!                                        explicit unlock on the fault-exit
//!                                        path :863)
//!                                       -> ATOMIC_LOCK: Mutex<()> direct
//!                                          static (drop guard explicitly
//!                                          before exit(139), as C unlocks)
//!
//! main.c
//!   Defines NO mutable globals of its own. It is a writer of others':
//!   TRACE/TRACE_IMPORTS/MAX_STEPS from env (:104-106, before load_file),
//!   GUEST_EXEC_PATH + GUEST_IMAGE_ACTUAL (:111-112, right after map_guest,
//!   before load_guest_deps), and the CPU TLS zero/init (:158-164).
//!   info/imports modes only read LOADER after load_file.
//!
//! Immutable C tables are NOT globals and need no runtime storage:
//! variadic_fixed table (hostcall.c:8), remap table (:105), math_fp tables
//! (:147-148), sret_tab (:2135), skip_sels (:621), retain/release name lists
//! (:1937-1938) become plain Rust `const` slices in their owning slices.
//!
//! ---------------------------------------------------------------------------
//! DESIGN RATIONALE (representation rules used throughout)
//! ---------------------------------------------------------------------------
//! * Scalars read on hot paths / written once: AtomicBool / AtomicU64
//!   (Relaxed; C reads them as plain values, Relaxed preserves every
//!   observable outcome and removes the C data races). STORE_GEN keeps
//!   C's exact RELAXED fetch_add and also fixes interp.c:862, where C
//!   reads g_store_gen non-atomically under atomic_lock while wr_mem
//!   bumps it unlocked -- Rust loads atomically under the same lock.
//! * Growable process registries: OnceLock<Mutex<Vec<...>>> (or the
//!   struct in slice sections below). C's huge fixed BSS arrays become
//!   heap Vecs allocated on first use; counts are Vec::len(), capacities
//!   from the C #defines are still enforced at the insert sites.
//! * Indexes C did not have: IMPORTS adds HashMap name->idx and
//!   fn_addr->idx (first-wins, matching C's linear scans) because
//!   resolve by name and import_name_for_pc are hot. The guest-sym hash
//!   is kept algorithm-identical instead: its insert-failure-after-1024-
//!   probes and index-ordered Vec are observable via
//!   register_exports_current's underscore-variant pass.
//! * LOADER is ONE Mutex<LoaderImage>, not ~30 statics: C swaps the
//!   whole set atomically-by-convention in dep_phase1/2. Rust protocol:
//!   loader_take()/loader_install() swap the image under the lock and
//!   the caller then works on its OWNED LoaderImage with no guard held
//!   (binds, inits, guest calls) -- the lock is never held across
//!   run_interp. Snapshot = Clone (Arc file shared, like C pointers).
//! * Raw pointers that escape (dl_find_handle, dl_capture steal, dmap
//!   bufs, exec_path) become Arc / mem::take / Box / CString: the Rust
//!   value handed out must outlive the lock by construction.
//! * thread_local! Cells for everything the SIGSEGV handler touches
//!   (FAULT_*): a RefCell or Mutex there could deadlock/panic inside
//!   the handler. Cell<*mut c_void> for FAULT_JB holds the address of
//!   the platform sigjmp_buf owned by the setjmp slice (std has no
//!   setjmp type); null = never armed. Handler stacks/TCB are lazy
//!   per-thread mmap/calloc exactly as C, stored as usize/*mut cells;
//!   first use must add_region (REGIONS write) as C does.
//! * Poison policy: lock() below recovers the inner value on poison
//!   (into_inner). C mutexes have no poison state; a panic while
//!   holding a registry guard in Rust leaves the data ours to inspect,
//!   and refusing all later resolution would diverge more from C.
//!
//! ---------------------------------------------------------------------------
//! INITIALIZATION ORDER (mirrors C run_mode, main.c:103-192)
//! ---------------------------------------------------------------------------
//! 0. Process start: every OnceLock empty, atomics 0/false, TLS zeroed.
//!    (C BSS zero-init.) First accessors initialize on demand.
//! 1. Env config: TRACE/TRACE_IMPORTS/MAX_STEPS set (main.c:104-106).
//! 2. load_file: LOADER locked, LoaderImage filled (file Arc, hdr copy,
//!    segs/sections/libs/rpaths capped, dyld-info scalars reset-to-0
//!    first as loader.c:48-57). Single-threaded in C and here.
//! 3. map_guest: slide/image_actual/entry rebased under LOADER; each
//!    segment add_region (REGIONS write) nested LOADER > REGIONS.
//! 4. GUEST_EXEC_PATH.set(realpath) + GUEST_IMAGE_ACTUAL.store
//!    (main.c:111-112) -- before deps, so dep dlopen resolution sees it.
//! 5. register_exports_current: GUEST_SYMS adds (+capture OFF).
//! 6. load_guest_deps: per dep -- loader_take(main), load+map dep,
//!    exports (GUEST_SYMS, REEXPORTS appends), DEP_IMAGES_COUNT++,
//!    snapshot dep LoaderImage clone, loader_install(main back);
//!    then resolve_reexports (snapshot REEXPORTS, then GUEST_SYMS
//!    lookup/add unlocked); then per dep phase2 -- take(main),
//!    install(dep), apply binds (IMPORTS, GUEST_SYMS, REGIONS via
//!    wr_mem), scan TLV (TLV + REGIONS), objc class/category registries,
//!    patch ivars, capture dep inits into the snapshot; install(main).
//!    Finally DEP_INITS assembled in REVERSE dep order (loader.c:572).
//! 7. Main binds/TLV/objc scans (same locks, main image installed).
//! 8. Guest stack add_region; CPU TLS zeroed + entry set; initializers
//!    run from a COPY of DEP_INITS + main inits; run_interp installs
//!    the fault handler on every entry (interp.c:71-72).
//! Lazy one-time (whenever first reached, any thread): OBJC_RT
//! (get_or_init), PROXY_CLASS (Mutex<Option>), IMPORTS.libsystem/S SDL
//! handles (under IMPORTS lock, C parity), guest-sym hash Vec (in
//! GUEST_SYMS::new), HANDLER_STACK/IMP_STACK/TLV blocks/TLS dtors
//! (per-thread, on first guest call / TLV bootstrap on that thread).
//!
//! ---------------------------------------------------------------------------
//! LOCK ORDERING (global; acquire strictly in this order when nested)
//! ---------------------------------------------------------------------------
//!  L0 LOADER            (only for take/install/load/map short sections)
//!  L1 IMPORTS           (resolve_symbol holds it across guest-sym
//!                        lookup + dlsym/dlopen -- C parity hostcall.c:72-135)
//!  L2 GUEST_SYMS        (incl. capture; lookup/add)
//!  L3 REGIONS (RwLock)  (leaf-most: in_regions read inside rd/wr_mem
//!                        from everywhere; never held across a guest call)
//!  L4 TLV               (never held across wr_mem: collect keys first)
//!  L5 ATEXIT_LIST       (unlink under lock, handler runs unlocked)
//!  L6 THREADS           (brief insert/find/mark only)
//!  L7 DL_IMAGES         (brief find/insert/dec; syms read via Arc after)
//!  L8 REEXPORTS         (snapshot under lock, resolve unlocked)
//!  L9 PROXIES, MIRRORS, GUEST_CLASSES, GUEST_CATEGORIES, DIR_BUFS,
//!     DISPATCH_F_CACHE (each independent; MIRRORS/PROXIES never held
//!     across class creation -- check, drop, create, re-lock, insert;
//!     class/category iterations copy a snapshot vec first)
//!  ATOMIC_LOCK (interp) is taken only with CPU TLS held-by-nobody and
//!     no registry guard -- it wraps raw guest memcpy only.
//!  EXCEPTION -- PTHREAD_ONCE_LOCK: outermost and held across the guest
//!     handler (C parity), with TL_ONCE_DEPTH for same-thread nesting.
//!     Never acquire it while holding any L0-L9 guard; nothing else may
//!     be acquired by the once branches before it (dispatch entry).
//!  General rules matching C:
//!   - No registry guard is held across run_interp/run_guest_fn2/host
//!     calls, except PTHREAD_ONCE_LOCK (above) and IMPORTS during
//!     resolve_symbol's own dlsym/dlopen (leaf libc calls, C parity).
//!   - drain_atexit_filtered / drain_tlv_dtors: pop under lock/TLS,
//!     run handler with nothing held (handlers may re-register).
//!   - Fault TLS Cells are lock-free by construction; the handler
//!     touches only FAULT_ARMED/FAULT_ADDR/FAULT_JB Cells.
//!   - rd_mem/wr_mem slow path: REGIONS read guard is released before
//!     the sigsetjmp-guarded memcpy (FAULT_ARMED window holds no locks).

use std::cell::{Cell, RefCell, UnsafeCell};
use std::collections::HashMap;
use std::ffi::CString;
use std::os::raw::c_char;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};

// ---------------------------------------------------------------------------
// Capacities (exact C values; enforced at insert sites in owning slices)
// ---------------------------------------------------------------------------

pub const MAX_REGIONS: usize = 65_536; // tl.h:45
pub const MAX_IMPORTS: usize = 200_000; // tl.h:67
pub const MAX_GUEST_SYMS: usize = 200_000; // tl.h:68
pub const GUEST_SYM_HASH_SIZE: usize = 262_144; // hostcall.c:22 (power of 2)
pub const MAX_SEGS: usize = 64; // loader.c:8
pub const MAX_SECTIONS: usize = 1024; // loader.c:15
pub const MAX_LIBS: usize = 32; // hostcall.c:19 / loader.c:82
pub const MAX_RPATHS: usize = 16; // loader.c:17
pub const MAX_DEP_INITS: usize = 512; // loader.c:18 (g_dep_inits)
pub const MAX_SNAP_INITS: usize = 256; // loader.c:404 (LoaderSnap.inits, slice 45)
pub const MAX_REEXPORTS: usize = 16_384; // loader.c:286
pub const MAX_TLV: usize = 8192; // hostcall.c:29
pub const MAX_GCLASSES: usize = 8192; // hostcall.c:353
pub const MAX_GCATS: usize = 4096; // hostcall.c:370
pub const MAX_PROXIES: usize = 4096; // hostcall.c:544
pub const MAX_MIRRORS: usize = 1024; // hostcall.c:551
pub const MAX_ONCE_SHADOW: usize = 1024; // hostcall.c:1741,1758
pub const MAX_DISPATCH_CACHE: usize = 8; // hostcall.c:1626
pub const DIRBUF_SIZE: usize = 600; // hostcall.c:1898 malloc(600)
pub const DL_ERROR_SIZE: usize = 512; // hostcall.c:1479
pub const TCB_SIZE: usize = 4096; // hostcall.c/interp lazy calloc(1,4096)
pub const HANDLER_STACK_SIZE: usize = 8 * 1024 * 1024; // hostcall.c:1401
pub const MAIN_STACK_SIZE: usize = 8 * 1024 * 1024; // main.c:131 / hostcall.c:2197

// ---------------------------------------------------------------------------
// Lock helpers (poison policy: recover inner, see module docs)
// ---------------------------------------------------------------------------

pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}
pub fn rw_read<T>(m: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    m.read().unwrap_or_else(|e| e.into_inner())
}
pub fn rw_write<T>(m: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    m.write().unwrap_or_else(|e| e.into_inner())
}

// ---------------------------------------------------------------------------
// Process-wide atomic scalars (memory.c:5,7,165; hostcall.c:69-70)
// ---------------------------------------------------------------------------

/// `g_trace` (memory.c:5): per-insn trace, set once from TL_TRACE.
pub static TRACE: AtomicBool = AtomicBool::new(false);
/// `g_trace_imports` (memory.c:5): set once from TL_TRACE_IMPORTS.
pub static TRACE_IMPORTS: AtomicBool = AtomicBool::new(false);
/// `g_max_steps` (memory.c:7): 0 = unlimited, set once from TL_MAX_STEPS.
pub static MAX_STEPS: AtomicU64 = AtomicU64::new(0);
/// `g_store_gen` (memory.c:165): bumped (RELAXED) by every guest store /
/// atomic store; LDXR snapshots it, STXR compares it (interp.c:858-864).
pub static STORE_GEN: AtomicU64 = AtomicU64::new(0);
/// `g_guest_image_actual` (hostcall.c:69): main image base mirror, set
/// once at main.c:112 after map_guest; runtime dlopen images never set it.
pub static GUEST_IMAGE_ACTUAL: AtomicU64 = AtomicU64::new(0);
/// `g_dep_images_count` (hostcall.c:70): ++ per dep_phase1 success.
pub static DEP_IMAGES_COUNT: AtomicU64 = AtomicU64::new(0);

// ---------------------------------------------------------------------------
// Guest region registry (memory.c:27-29) -- algorithm in slice 56
// ---------------------------------------------------------------------------

/// `Region { lo, hi }` (tl.h:46): half-open `[lo, hi)`; tombstone `lo == hi`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Region {
    pub lo: u64,
    pub hi: u64,
}

/// Sorted slot table + live count (slice 56 D1: `nlive` lives here, not
/// in a separate global; tombstones = slots.len() - nlive, computed).
/// Capacity MAX_REGIONS is enforced by the slice-56 add/remove logic.
#[derive(Clone, Debug, Default)]
pub struct RegionRegistry {
    pub slots: Vec<Region>,
    pub nlive: usize,
}

impl RegionRegistry {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn tombstones(&self) -> usize {
        self.slots.len() - self.nlive
    }
}

/// `g_regions` + `g_nregions` + `g_regions_lock` (memory.c:27-29), folded.
/// RwLock (not C's Mutex) because `in_regions` is the hottest read in the
/// process and C's reader was unlocked; see module docs.
pub static REGIONS: OnceLock<RwLock<RegionRegistry>> = OnceLock::new();
pub fn regions() -> &'static RwLock<RegionRegistry> {
    REGIONS.get_or_init(|| RwLock::new(RegionRegistry::new()))
}

// ---------------------------------------------------------------------------
// Imports (hostcall.c:4-5,18,80) -- resolution logic stays in hostcall slice
// ---------------------------------------------------------------------------

/// `Import` (tl.h:69): `fn` renamed, held as a raw address (host fn,
/// guest address, `host_stub`, or the TLV bootstrap shim -- all one usize
/// in C). `warned` is written 0 at every insert and never read in C;
/// kept for parity.
#[derive(Clone, Debug)]
pub struct Import {
    pub name: String,
    pub fn_addr: usize,
    pub warned: bool,
}

/// `g_imports`/`g_nimports` (hostcall.c:4) + lazy handles that C keeps in
/// `g_libsystem` (:5) and the resolve_symbol-local statics (:80). C holds
/// `g_imports_lock` for the whole of resolve_symbol, so the SDL/libsystem
/// latches need no synchronization of their own here.
#[derive(Default)]
pub struct ImportRegistry {
    pub entries: Vec<Import>,
    /// name -> entries index (C: linear scan; first-wins preserved).
    pub by_name: HashMap<String, u32>,
    /// fn_addr -> entries index, first registered name wins (C:
    /// import_name_for_pc returns the first linear match).
    pub by_fn: HashMap<usize, u32>,
    /// `g_libsystem` (hostcall.c:5): None = not yet dlopen'd (retried on
    /// every resolve while None, as in C); handle as usize, never closed.
    pub libsystem: Option<usize>,
    /// `sdl2h` (hostcall.c:80): set once, on the first `SDL*` resolve.
    pub sdl2: Option<usize>,
    /// `sdl3h` (hostcall.c:80).
    pub sdl3: Option<usize>,
    /// `sdl_tried` (hostcall.c:80): latches after the first attempt even
    /// if both dlopens failed (no retry, as in C).
    pub sdl_tried: bool,
}

impl ImportRegistry {
    /// Append if under MAX_IMPORTS and name absent (C checks presence
    /// before every insert site); returns false = not cached (the C
    /// caller still returns the fn to the guest).
    pub fn push(&mut self, name: &str, fn_addr: usize) -> bool {
        if self.entries.len() >= MAX_IMPORTS || self.by_name.contains_key(name) {
            return false;
        }
        let idx = self.entries.len() as u32;
        self.entries.push(Import {
            name: name.to_owned(),
            fn_addr,
            warned: false,
        });
        self.by_name.insert(name.to_owned(), idx);
        self.by_fn.entry(fn_addr).or_insert(idx);
        true
    }
}

/// `g_imports`/`g_nimports`/`g_imports_lock` (hostcall.c:4,18).
pub static IMPORTS: OnceLock<Mutex<ImportRegistry>> = OnceLock::new();
pub fn imports() -> &'static Mutex<ImportRegistry> {
    IMPORTS.get_or_init(|| Mutex::new(ImportRegistry::default()))
}

// ---------------------------------------------------------------------------
// Guest symbols + hash + dlopen capture (hostcall.c:21-24,41)
// ---------------------------------------------------------------------------

/// `GuestSym { char *name; uint64_t addr }` (tl.h:73), name owned.
#[derive(Clone, Debug)]
pub struct GuestSym {
    pub name: String,
    pub addr: u64,
}

/// FNV-1a 32-bit over the name bytes, masked to the table (hostcall.c:25).
fn guest_sym_hash(name: &str) -> usize {
    let mut h: u32 = 2166136261;
    for b in name.as_bytes() {
        h ^= u32::from(*b);
        h = h.wrapping_mul(16777619);
    }
    h as usize & (GUEST_SYM_HASH_SIZE - 1)
}

/// `g_guest_syms` + `g_nguest_syms` + `g_guest_hash` + `g_guest_hash_init`
/// (hostcall.c:21-24) + `g_dl_capture*` (:41), folded into one mutex.
/// The hash allocation replaces the lazy `memset(...,0xFF)` init flag:
/// it happens once, in `new`, under the same lock C's first caller held.
pub struct GuestSymRegistry {
    /// `g_guest_syms[..g_nguest_syms]`: insertion order is observable
    /// (register_exports_current index pass), hence Vec, hence kept.
    pub syms: Vec<GuestSym>,
    /// Open-addressing slots into `syms`; -1 = empty (C int32 index).
    pub hash: Vec<i32>,
    /// `g_dl_capture` (:41): symbols added while capture is armed;
    /// taken (mem::take) by the dlopen handler into the DlImg.
    pub capture: Vec<GuestSym>,
    /// `g_dl_capture_on` (:41): armed only around dep_phase1 of the
    /// first image in a runtime dlopen closure (loader.c:593-595).
    /// Non-reentrant, exactly as in C.
    pub capture_on: bool,
}

impl GuestSymRegistry {
    pub fn new() -> Self {
        Self {
            syms: Vec::new(),
            hash: vec![-1; GUEST_SYM_HASH_SIZE],
            capture: Vec::new(),
            capture_on: false,
        }
    }

    /// `guest_sym_lookup` (hostcall.c:31-40): linear probe <=1024 from
    /// the FNV slot; first empty slot => 0 (not found); 0 is also the
    /// "found addr 0" sentinel, which `add` never inserts.
    pub fn lookup(&self, name: &str) -> u64 {
        let h = guest_sym_hash(name);
        for probe in 0..1024 {
            let idx = self.hash[(h + probe) & (GUEST_SYM_HASH_SIZE - 1)];
            if idx < 0 {
                return 0;
            }
            if self.syms[idx as usize].name == name {
                return self.syms[idx as usize].addr;
            }
        }
        0
    }

    /// `guest_sym_add` (hostcall.c:42-66), order preserved: addr 0 drops
    /// first; capture append happens even for duplicates and even when
    /// the main table is full; main insert is first-wins and silently
    /// dropped at MAX_GUEST_SYMS; a name whose 1024 probe slots are all
    /// taken stays in `syms` but unreachable via `lookup` (C parity).
    pub fn add(&mut self, name: &str, addr: u64) {
        if addr == 0 {
            return;
        }
        if self.capture_on {
            self.capture.push(GuestSym {
                name: name.to_owned(),
                addr,
            });
        }
        if self.syms.len() >= MAX_GUEST_SYMS || self.lookup(name) != 0 {
            return;
        }
        let slot = self.syms.len() as i32;
        self.syms.push(GuestSym {
            name: name.to_owned(),
            addr,
        });
        let h = guest_sym_hash(name);
        for probe in 0..1024 {
            let pos = (h + probe) & (GUEST_SYM_HASH_SIZE - 1);
            if self.hash[pos] < 0 {
                self.hash[pos] = slot;
                break;
            }
        }
    }

    /// Arm/disarm capture (loader.c:593-595 `g_dl_capture_on` writes).
    pub fn set_capture_on(&mut self, on: bool) {
        self.capture_on = on;
    }

    /// Steal the capture (hostcall.c:2047-2048 pointer hand-off + reset).
    pub fn take_capture(&mut self) -> Vec<GuestSym> {
        std::mem::take(&mut self.capture)
    }
}

impl Default for GuestSymRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// `g_guest_syms` + `g_guest_hash` + `g_dl_capture*` (no lock in C --
/// the mutex here is the fix, cf. module lock order L2).
pub static GUEST_SYMS: OnceLock<Mutex<GuestSymRegistry>> = OnceLock::new();
pub fn guest_syms() -> &'static Mutex<GuestSymRegistry> {
    GUEST_SYMS.get_or_init(|| Mutex::new(GuestSymRegistry::new()))
}

// ---------------------------------------------------------------------------
// Loader image (loader.c:5-18; g_libs hostcall.c:19, g_libhandles :67)
// ---------------------------------------------------------------------------

/// `mach_header_64` copy (C keeps `g_hdr` as a pointer into `g_file`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct MachHeader64 {
    pub magic: u32,
    pub cputype: i32,
    pub cpusubtype: i32,
    pub filetype: u32,
    pub ncmds: u32,
    pub sizeofcmds: u32,
    pub flags: u32,
    pub reserved: u32,
}

/// Owned copy of `segment_command_64` (C: `g_segs[i]` pointers into
/// `g_file`; copies make snapshot swaps borrow-safe, slice 37 agrees).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SegmentInfo {
    pub cmd: u32,
    pub cmdsize: u32,
    pub segname: [u8; 16],
    pub vmaddr: u64,
    pub vmsize: u64,
    pub fileoff: u64,
    pub filesize: u64,
    pub maxprot: i32,
    pub initprot: i32,
    pub nsects: u32,
    pub flags: u32,
}

/// Owned copy of `section_64` (C: `g_sections[i]` pointers into `g_file`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SectionInfo {
    pub sectname: [u8; 16],
    pub segname: [u8; 16],
    pub addr: u64,
    pub size: u64,
    pub offset: u32,
    pub align: u32,
    pub reloff: u32,
    pub nreloc: u32,
    pub flags: u32,
    pub reserved1: u32,
    pub reserved2: u32,
    pub reserved3: u32,
}

/// The whole active-image global set (loader.c:5-18 + hostcall.c:19,67),
/// one struct so dep_phase1/2 swap it atomically (slice 45 semantics).
/// Counts (`g_nsegs` etc.) are the Vec lengths; `g_filesize` is
/// `file.len()` (load_file sets both from the same ftell in C).
/// `Clone` is the LoaderSnap copy: the Arc file buffer is shared
/// (C shallow pointer copy), the small Vecs are copied.
#[derive(Clone, Debug, Default)]
pub struct LoaderImage {
    /// `g_file` (loader.c:5): whole file; Arc so snapshots share the
    /// bytes C's leaking shallow copies share. Never mutated after load.
    pub file: Arc<[u8]>,
    /// `g_slice_off` (loader.c:6): Mach-O slice offset in `file`.
    pub slice_off: u64,
    /// `g_hdr` (loader.c:7): header copy (C: pointer to file+slice_off).
    pub hdr: MachHeader64,
    /// `g_segs[..g_nsegs]` (loader.c:8), cap MAX_SEGS.
    pub segs: Vec<SegmentInfo>,
    /// `g_entry_pref` (loader.c:9): preferred, then actual after map.
    pub entry_pref: u64,
    /// `g_image_pref_base` (loader.c:9): reset to min vmaddr by map_guest.
    pub image_pref_base: u64,
    /// `g_slide` (loader.c:9).
    pub slide: u64,
    /// `g_image_actual` (loader.c:9): reservation base from map_guest.
    pub image_actual: u64,
    /// `g_routines_init_pref` (loader.c:10): LC_ROUTINES_64 init, rebased.
    pub routines_init_pref: u64,
    /// `g_chained_off/g_chained_size` (loader.c:11).
    pub chained_off: u32,
    pub chained_size: u32,
    /// `g_bind_off/g_bind_size` (loader.c:12).
    pub bind_off: u32,
    pub bind_size: u32,
    /// `g_weak_off/g_weak_size` (loader.c:12).
    pub weak_off: u32,
    pub weak_size: u32,
    /// `g_lazy_off/g_lazy_size` (loader.c:12).
    pub lazy_off: u32,
    pub lazy_size: u32,
    /// `g_rebase_off/g_rebase_size` (loader.c:12).
    pub rebase_off: u32,
    pub rebase_size: u32,
    /// `g_symoff/g_nsyms/g_stroff/g_strsize` (loader.c:13).
    pub symoff: u32,
    pub nsyms: u32,
    pub stroff: u32,
    pub strsize: u32,
    /// `g_indirect_off/g_nindirect` (loader.c:14).
    pub indirect_off: u32,
    pub nindirect: u32,
    /// `g_sections[..g_nsections]` (loader.c:15), cap MAX_SECTIONS.
    pub sections: Vec<SectionInfo>,
    /// `g_exports_off/g_exports_size` (loader.c:16).
    pub exports_off: u32,
    pub exports_size: u32,
    /// `g_rpaths[..g_nrpaths]` (loader.c:17, strdup'd), cap MAX_RPATHS.
    pub rpaths: Vec<String>,
    /// `g_libs[..g_nlibs]` (hostcall.c:19, strdup'd by load_file), cap 32.
    pub libs: Vec<String>,
    /// `g_libhandles[..]` (hostcall.c:67): parallel to `libs` by index,
    /// None until resolve_symbol dlopens that entry (host-call fallback
    /// tier); handles as usize, never closed. Pushed together with libs.
    pub libhandles: Vec<Option<usize>>,
}

/// `g_file`/`g_hdr`/`g_segs`/... (loader.c:5-18) as one locked image.
pub static LOADER: OnceLock<Mutex<LoaderImage>> = OnceLock::new();
pub fn loader() -> &'static Mutex<LoaderImage> {
    LOADER.get_or_init(|| Mutex::new(LoaderImage::default()))
}

/// dep_phase1/2 take-out half: remove the active image (leaving a
/// default empty one) WITHOUT holding the guard afterwards, so binds /
/// guest calls inside the phase run lock-free on the owned image.
/// Pair with `loader_install`.
pub fn loader_take() -> LoaderImage {
    let mut guard = lock(loader());
    std::mem::take(&mut *guard)
}

/// dep_phase1/2 install half: put `img` active, return the previously
/// active image (the caller's saved state) for the restore step.
pub fn loader_install(img: LoaderImage) -> LoaderImage {
    let mut guard = lock(loader());
    std::mem::replace(&mut *guard, img)
}

/// `g_dep_inits[512]` + `g_ndep_inits` (loader.c:18): NOT part of
/// LoaderImage/LoaderSnap (C snap_save never copies it); assembled
/// once after all dep phase2s, read once by main.c initializers.
#[derive(Debug, Default)]
pub struct DepInitList {
    pub inits: Vec<u64>,
}
pub static DEP_INITS: OnceLock<Mutex<DepInitList>> = OnceLock::new();
pub fn dep_inits() -> &'static Mutex<DepInitList> {
    DEP_INITS.get_or_init(|| Mutex::new(DepInitList::default()))
}

/// `g_reexp_names`/`g_reexp_imports`/`g_nreexp` (loader.c:286): parallel
/// arrays zipped into one Vec; appends stop at MAX_REEXPORTS (C parity);
/// entries are never removed (resolve_reexports is idempotent).
#[derive(Clone, Debug)]
pub struct Reexport {
    /// `g_reexp_names[i]`: name being defined by this re-export.
    pub export_name: String,
    /// `g_reexp_imports[i]`: import name to resolve it from.
    pub import_name: String,
}
pub static REEXPORTS: OnceLock<Mutex<Vec<Reexport>>> = OnceLock::new();
pub fn reexports() -> &'static Mutex<Vec<Reexport>> {
    REEXPORTS.get_or_init(|| Mutex::new(Vec::new()))
}

/// `g_guest_exec_path` (hostcall.c:68): set once (main.c:111). CString
/// so the stable heap address can be handed to guest code as-is.
pub static GUEST_EXEC_PATH: OnceLock<CString> = OnceLock::new();

/// Set the guest exec path (main.c:111 `realpath ? strdup : strdup`);
/// later calls are ignored (C assigns once before deps load).
pub fn set_guest_exec_path(path: &str) -> bool {
    match CString::new(path) {
        Ok(s) => GUEST_EXEC_PATH.set(s).is_ok(),
        Err(_) => false,
    }
}

/// The stored path as &str (dl_resolve_guest_path dirname source).
pub fn guest_exec_path() -> Option<&'static str> {
    GUEST_EXEC_PATH
        .get()
        .map(|s| s.to_str().unwrap_or(""))
}

/// Raw pointer for guest-visible returns (NSGetExecutablePath etc.);
/// null when unset, as C's NULL `g_guest_exec_path` guards produce.
pub fn guest_exec_path_ptr() -> *const c_char {
    GUEST_EXEC_PATH
        .get()
        .map(|s| s.as_ptr())
        .unwrap_or(ptr::null())
}

// ---------------------------------------------------------------------------
// TLS descriptors (hostcall.c:29; filled by scan_tlv_image loader.c:354)
// ---------------------------------------------------------------------------

/// `TlvDesc` (tl.h:100): `init_funcs` is the image-shared malloc'd array
/// in C (one allocation shared by all descs of an image, leaked) --
/// Arc<[u64]> is that sharing, owned. `n_init_funcs` = init_funcs.len().
#[derive(Clone, Debug)]
pub struct TlvDesc {
    pub desc_addr: u64,
    pub image_id: i32,
    pub template_addr: u64,
    pub template_size: u64,
    pub init_funcs: Arc<[u64]>,
    pub key: i32,
}

/// `g_tlv[8192]` + `g_ntlv` + counters (hostcall.c:29). Counter order
/// in scan_tlv_image is observable (keys are written into guest memory):
/// image_id = image_counter then += 1 (post-increment, per image);
/// key = ++key_counter (pre-increment, per descriptor).
#[derive(Default)]
pub struct TlvRegistry {
    pub descs: Vec<TlvDesc>,
    pub key_counter: i32,
    pub image_counter: i32,
}

impl TlvRegistry {
    /// `g_tlv_image_counter++` (loader.c:366).
    pub fn next_image_id(&mut self) -> i32 {
        let id = self.image_counter;
        self.image_counter += 1;
        id
    }
    /// `++g_tlv_key_counter` (loader.c:377).
    pub fn next_key(&mut self) -> i32 {
        self.key_counter += 1;
        self.key_counter
    }
}
pub static TLV: OnceLock<Mutex<TlvRegistry>> = OnceLock::new();
pub fn tlv() -> &'static Mutex<TlvRegistry> {
    TLV.get_or_init(|| Mutex::new(TlvRegistry::default()))
}

// ---------------------------------------------------------------------------
// Guest atexit list (hostcall.c:1391-1393)
// ---------------------------------------------------------------------------

/// `AtexitNode { fn, arg, dso, next }` (:1391), `fn` renamed.
#[derive(Clone, Copy, Debug)]
pub struct AtexitNode {
    pub fn_addr: u64,
    pub arg: u64,
    pub dso: u64,
}

/// `g_atexit_list` (:1392) as a stack Vec (head = end). drain pops the
/// topmost match and runs it with no guard held (hostcall.c:1421-1429).
#[derive(Default)]
pub struct AtexitRegistry {
    pub nodes: Vec<AtexitNode>,
}

impl AtexitRegistry {
    /// `atexit_push` (:1395-1398): prepend.
    pub fn push(&mut self, fn_addr: u64, arg: u64, dso: u64) {
        self.nodes.push(AtexitNode { fn_addr, arg, dso });
    }
    /// Drain step (:1422-1426): dso == 0 matches everything (pop top);
    /// otherwise the topmost node with that dso, removed in place.
    pub fn pop_filtered(&mut self, dso_filter: u64) -> Option<AtexitNode> {
        if dso_filter == 0 {
            return self.nodes.pop();
        }
        let pos = self.nodes.iter().rposition(|n| n.dso == dso_filter)?;
        Some(self.nodes.remove(pos))
    }
}
/// `g_atexit_list` + `g_atexit_lock` (hostcall.c:1392-1393).
pub static ATEXIT_LIST: OnceLock<Mutex<AtexitRegistry>> = OnceLock::new();
pub fn atexit_list() -> &'static Mutex<AtexitRegistry> {
    ATEXIT_LIST.get_or_init(|| Mutex::new(AtexitRegistry::default()))
}

// ---------------------------------------------------------------------------
// Guest thread registry (hostcall.c:220-227)
// ---------------------------------------------------------------------------

/// `ThreadCtx` (:220-225). `host` (pthread_t, written post-create under
/// lock in C) is AtomicUsize (0 = unset); `retval` (written unlocked by
/// the owning thread at :2208) is AtomicU64; `detached` AtomicBool.
/// No `next`: the Vec + Arc replaces the malloc/free list lifecycle
/// (join removes its Arc; a detached thread drops the last Arc itself).
pub struct ThreadCtx {
    pub host: AtomicUsize,
    pub guest_start: u64,
    pub arg: u64,
    pub retval: AtomicU64,
    pub detached: AtomicBool,
}

impl ThreadCtx {
    pub fn new(guest_start: u64, arg: u64) -> Self {
        Self {
            host: AtomicUsize::new(0),
            guest_start,
            arg,
            retval: AtomicU64::new(0),
            detached: AtomicBool::new(false),
        }
    }
    pub fn set_host(&self, host: usize) {
        self.host.store(host, Ordering::Relaxed);
    }
    pub fn host(&self) -> usize {
        self.host.load(Ordering::Relaxed)
    }
}

/// `g_threads` + `g_threads_lock` (hostcall.c:226-227).
pub static THREADS: OnceLock<Mutex<Vec<Arc<ThreadCtx>>>> = OnceLock::new();
pub fn threads() -> &'static Mutex<Vec<Arc<ThreadCtx>>> {
    THREADS.get_or_init(|| Mutex::new(Vec::new()))
}

// ---------------------------------------------------------------------------
// ObjC runtime cache (hostcall.c:238-277,286) -- fn addrs as usize
// ---------------------------------------------------------------------------

/// Every `p_*` static (:238-277) in one OnceLock value; None = dlsym
/// failed / not present (C NULL checks at each call site). The
/// `objc_rt_init` port builds this once via `get_or_init` (hostcall
/// slice), replacing the ready/tried latch pair: init runs exactly
/// once and a partial result is cached, as C's `tried=1` does.
#[derive(Clone, Copy, Debug, Default)]
pub struct ObjcRuntime {
    pub sel_register_name: Option<usize>, // p_sel_registerName_fn
    pub object_get_class: Option<usize>,  // p_object_getClass_fn
    pub class_get_instance_method: Option<usize>, // p_getinst_fn
    pub class_get_class_method: Option<usize>, // p_getcls_fn
    pub method_get_type_encoding: Option<usize>, // p_getenc_fn
    pub ns_get_size_and_alignment: Option<usize>, // p_sizealign_fn (CoreFoundation)
    pub sel_get_name: Option<usize>,      // p_sel_getName_fn
    pub objc_get_class: Option<usize>,    // p_objc_getClass_fn
    pub class_add_method: Option<usize>,  // p_class_addMethod_fn
    pub class_add_ivar: Option<usize>,    // p_class_addIvar_fn
    pub objc_allocate_class_pair: Option<usize>, // p_allocateClassPair_fn
    pub objc_register_class_pair: Option<usize>, // p_registerClassPair_fn
    pub class_create_instance: Option<usize>, // p_class_createInstance_fn
    pub object_set_ivar: Option<usize>,   // p_object_setIvar_fn
    pub object_get_ivar: Option<usize>,   // p_object_getIvar_fn
    pub objc_msg_send: Option<usize>,     // p_objc_msgSend_fn
    pub objc_msg_send_stret: Option<usize>, // p_objc_msgSend_stret_fn
    pub class_get_instance_size: Option<usize>, // p_class_getInstanceSize_fn
    pub class_is_meta_class: Option<usize>, // p_class_isMetaClass_fn
    pub class_get_superclass: Option<usize>, // p_class_getSuperclass_fn
}

impl ObjcRuntime {
    /// `objc_rt_ready` (:286,311): the five core symbols present.
    /// (`tried` has no counterpart: OnceLock init is the latch.)
    pub fn ready(&self) -> bool {
        self.sel_register_name.is_some()
            && self.object_get_class.is_some()
            && self.class_get_instance_method.is_some()
            && self.method_get_type_encoding.is_some()
            && self.ns_get_size_and_alignment.is_some()
    }
}

/// The `p_*` cache (hostcall.c:238-277).
pub static OBJC_RT: OnceLock<ObjcRuntime> = OnceLock::new();

/// Install the filled runtime once (the hostcall slice's `objc_rt_init`
/// port builds the struct from dlopen/dlsym, then calls this; first
/// install wins, later calls return false -- C's `objc_rt_tried` latch).
/// The dlopen/dlsym sequence runs in the caller's init shim exactly
/// once via its own Once initialization, on the first thread that
/// needs ObjC.
pub fn init_objc_runtime(rt: ObjcRuntime) -> bool {
    OBJC_RT.set(rt).is_ok()
}

/// The initialized runtime (C call sites all run objc_rt_init() first;
/// callers here must have installed via `init_objc_runtime`).
pub fn objc_rt() -> &'static ObjcRuntime {
    OBJC_RT.get().expect("objc runtime not initialized")
}

// ---------------------------------------------------------------------------
// Proxy / mirror caches + guest ObjC registries (hostcall.c:353,370,511+)
// ---------------------------------------------------------------------------

/// `tl_proxy_class` + `tl_proxy_ivar` (hostcall.c:511-512). Options keep
/// ensure_class's retry-on-failure behavior (NULL class => retry next
/// call; class set but ivar lookup failed => ivar stays None).
#[derive(Clone, Copy, Debug, Default)]
pub struct ProxyClassCache {
    pub class: Option<usize>,
    pub ivar: Option<usize>,
}
pub static PROXY_CLASS: OnceLock<Mutex<ProxyClassCache>> = OnceLock::new();
pub fn proxy_class() -> &'static Mutex<ProxyClassCache> {
    PROXY_CLASS.get_or_init(|| Mutex::new(ProxyClassCache::default()))
}

/// `tl_proxies[i] { guest, proxy }` (hostcall.c:544), cap MAX_PROXIES.
/// At cap, tl_proxy_for returns the fresh proxy WITHOUT caching (the
/// caller-visible behavior the Vec preserves).
#[derive(Clone, Copy, Debug)]
pub struct ProxyEnt {
    pub guest: u64,
    pub proxy: usize,
}
pub static PROXIES: OnceLock<Mutex<Vec<ProxyEnt>>> = OnceLock::new();
pub fn proxies() -> &'static Mutex<Vec<ProxyEnt>> {
    PROXIES.get_or_init(|| Mutex::new(Vec::new()))
}

/// `TlMirrorEnt { gklass, mclass }` (hostcall.c:550-551), cap
/// MAX_MIRRORS. Creation recurses (superclass first, insert last), so
/// users follow check (lock, find, unlock) -> create (recursive,
/// unlocked) -> insert-if-absent (lock); a losing race leaks its class
/// exactly as C's unlocked double-create would.
#[derive(Clone, Copy, Debug)]
pub struct MirrorEnt {
    pub guest_klass: u64,
    pub mirror_class: usize,
}
pub static MIRRORS: OnceLock<Mutex<Vec<MirrorEnt>>> = OnceLock::new();
pub fn mirrors() -> &'static Mutex<Vec<MirrorEnt>> {
    MIRRORS.get_or_init(|| Mutex::new(Vec::new()))
}

/// `GuestClassReg { name, klass }` + `g_gclasses/g_ngclasses`
/// (hostcall.c:352-353), cap MAX_GCLASSES, dedup by klass at register.
#[derive(Clone, Debug)]
pub struct GuestClassReg {
    pub name: String,
    pub klass: u64,
}
pub static GUEST_CLASSES: OnceLock<Mutex<Vec<GuestClassReg>>> = OnceLock::new();
pub fn guest_classes() -> &'static Mutex<Vec<GuestClassReg>> {
    GUEST_CLASSES.get_or_init(|| Mutex::new(Vec::new()))
}

/// `GuestCategory { cls, inst_ml, class_ml }` + `g_gcats/g_ngcats`
/// (hostcall.c:369-370), cap MAX_GCATS, dedup by the triple at register.
#[derive(Clone, Copy, Debug)]
pub struct GuestCategory {
    pub cls: u64,
    pub inst_ml: u64,
    pub class_ml: u64,
}
pub static GUEST_CATEGORIES: OnceLock<Mutex<Vec<GuestCategory>>> = OnceLock::new();
pub fn guest_categories() -> &'static Mutex<Vec<GuestCategory>> {
    GUEST_CATEGORIES.get_or_init(|| Mutex::new(Vec::new()))
}

// ---------------------------------------------------------------------------
// dlopen registries (hostcall.c:1476-1479)
// ---------------------------------------------------------------------------

/// `DlImg` (:1476): `handle` is `image_actual | 1` (hostcall.c:2046);
/// `syms` is the stolen dl_capture Vec (owned here, never aliased);
/// immutable after publish except `refcount` (+1 per repeat dlopen,
/// -1 per dlclose while >0; mapping leaks by design in C and here).
/// Arc + interior atomic refcount replace C's raw-pointer escape from
/// dl_find_handle (:1544-1550): readers clone the Arc, drop DL_IMAGES,
/// then read syms/handle lock-free.
#[derive(Debug)]
pub struct DlImg {
    pub realpath: String,
    pub handle: u64,
    pub syms: Vec<GuestSym>,
    pub refcount: AtomicU32,
}

impl DlImg {
    pub fn inc_ref(&self) {
        self.refcount.fetch_add(1, Ordering::Relaxed);
    }
    /// dlclose (hostcall.c:2061): decrement only while > 0.
    pub fn dec_ref(&self) {
        if self.refcount.load(Ordering::Relaxed) > 0 {
            self.refcount.fetch_sub(1, Ordering::Relaxed);
        }
    }
    pub fn refs(&self) -> u32 {
        self.refcount.load(Ordering::Relaxed)
    }
}

/// `g_dl_images` + `g_dl_lock` (hostcall.c:1477-1478).
pub static DL_IMAGES: OnceLock<Mutex<Vec<Arc<DlImg>>>> = OnceLock::new();
pub fn dl_images() -> &'static Mutex<Vec<Arc<DlImg>>> {
    DL_IMAGES.get_or_init(|| Mutex::new(Vec::new()))
}

// ---------------------------------------------------------------------------
// pthread_once shadows + dispatch cache + readdir buffers
// (hostcall.c:1437,1626,1741,1758,1890)
// ---------------------------------------------------------------------------

/// `g_pthread_once_lock` (hostcall.c:1437): a UNIT mutex -- it guards
/// the shadow registries logically and is held across the guest
/// handler (see module docs). Data is NOT behind this mutex's type.
pub static PTHREAD_ONCE_LOCK: Mutex<()> = Mutex::new(());

/// `interp.c:822 atomic_lock`: serializes guest CASP pairs and the
/// STXR reservation check+store (held across the guarded memcpy;
/// drop explicitly before exit(139) on the fault path, as C unlocks).
pub static ATOMIC_LOCK: Mutex<()> = Mutex::new(());

/// `{ ctrl, done }` (hostcall.c:1741,1758): done is 0/1 stored (the
/// transient 2 = "guest word already says done" never persists).
#[derive(Clone, Copy, Debug)]
pub struct OnceEntry {
    pub ctrl: u64,
    pub done: i32,
}

/// Shadow table behind UnsafeCell: the ONLY synchronization is
/// PTHREAD_ONCE_LOCK (held by the accessing thread, or held by its
/// outer frame with TL_ONCE_DEPTH > 0). A Mutex<_> here would
/// self-deadlock the depth>0 nested pthread_once path that C allows.
pub struct OnceShadowRegistry {
    pub data: UnsafeCell<Vec<OnceEntry>>,
}

// SAFETY: by the access contract above -- every `data` access happens
// either while holding PTHREAD_ONCE_LOCK on this thread, or nested
// (depth > 0) under a frame that holds it on the SAME thread; no
// access ever races another. __call_once always locks first (nested
// __call_once deadlocks, C parity, never reaches the data twice).
unsafe impl Send for OnceShadowRegistry {}
unsafe impl Sync for OnceShadowRegistry {}

impl OnceShadowRegistry {
    /// SAFETY: caller holds PTHREAD_ONCE_LOCK (or depth>0 under it).
    pub fn data(&self) -> &mut Vec<OnceEntry> {
        unsafe { &mut *self.data.get() }
    }
}

/// `once_shadow/nshadow` (hostcall.c:1758-1759, pthread_once branch).
pub static ONCE_SHADOW: OnceLock<OnceShadowRegistry> = OnceLock::new();
pub fn once_shadow() -> &'static OnceShadowRegistry {
    ONCE_SHADOW.get_or_init(|| OnceShadowRegistry {
        data: UnsafeCell::new(Vec::new()),
    })
}

/// `once2_shadow/nshadow2` (hostcall.c:1741-1742, __call_once branch).
pub static ONCE2_SHADOW: OnceLock<OnceShadowRegistry> = OnceLock::new();
pub fn once2_shadow() -> &'static OnceShadowRegistry {
    ONCE2_SHADOW.get_or_init(|| OnceShadowRegistry {
        data: UnsafeCell::new(Vec::new()),
    })
}

/// `tl_resolve_dispatch_f` cache (:1626): (name, fn_addr), cap 8,
/// first-free-slot insert; C stores the caller's name pointer (literal
/// at every site) -- owned String here needs no lifetime caveat.
pub static DISPATCH_F_CACHE: OnceLock<Mutex<Vec<(String, usize)>>> = OnceLock::new();
pub fn dispatch_f_cache() -> &'static Mutex<Vec<(String, usize)>> {
    DISPATCH_F_CACHE.get_or_init(|| Mutex::new(Vec::new()))
}

/// readdir `dmap` (:1890): (DIR* as usize, 600-byte translated buffer).
/// ONE buffer per DIR* (C parity, incl. the unlocked post-lookup write);
/// Box keeps each buffer address-stable after handing its pointer out.
pub static DIR_BUFS: OnceLock<Mutex<Vec<(usize, Box<[u8; DIRBUF_SIZE]>)>>> =
    OnceLock::new();
pub fn dir_bufs() -> &'static Mutex<Vec<(usize, Box<[u8; DIRBUF_SIZE]>)>> {
    DIR_BUFS.get_or_init(|| Mutex::new(Vec::new()))
}

// ---------------------------------------------------------------------------
// Thread-locals: CPU + fault TLS (interp.c:4; memory.c:11-13,151)
// ---------------------------------------------------------------------------

/// `Cpu` (tl.h:61): `v` (C) renamed `simd`; `V` flag renamed
/// `v_overflow`. Copy, because guest-call save/restore is a by-value
/// memcpy in C (hostcall.c guest_call_imp_regs / run_guest_fn2).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Cpu {
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    pub n: bool,
    pub z: bool,
    pub c: bool,
    pub v_overflow: bool,
    pub simd: [[u64; 2]; 32],
}

impl Cpu {
    pub const fn new() -> Self {
        Self {
            x: [0; 31],
            sp: 0,
            pc: 0,
            n: false,
            z: false,
            c: false,
            v_overflow: false,
            simd: [[0; 2]; 32],
        }
    }
}

/// `TlvDtor { fn, arg }` (hostcall.c:1466), `fn` renamed.
#[derive(Clone, Copy, Debug)]
pub struct TlvDtor {
    pub fn_addr: u64,
    pub arg: u64,
}

thread_local! {
    /// `cpu` (interp.c:4). RULE: short borrows only -- clone out,
    /// drop borrow, run guest code, restore (reentrancy, module docs).
    pub static CPU: RefCell<Cpu> = RefCell::new(Cpu::new());

    /// `tl_tcb_ptr` (hostcall.c:30): lazy calloc(1,4096) block address,
    /// null until first MRS TPIDR_EL0 on this thread; never freed.
    pub static TL_TCB_PTR: Cell<*mut u8> = Cell::new(ptr::null_mut());

    /// `g_fault_jb` (memory.c:11): address of this thread's platform
    /// sigjmp_buf storage (allocated by the setjmp slice; std names no
    /// such type). Null until the first sigsetjmp. Separate Cell --
    /// never a RefCell -- because the SIGSEGV handler longjmps through
    /// it with no Rust borrow state to disturb.
    pub static FAULT_JB: Cell<*mut std::ffi::c_void> = Cell::new(ptr::null_mut());

    /// `g_fault_armed` (memory.c:11, volatile sig_atomic_t): 1 only
    /// around the guarded memcpy in rd_mem/wr_mem slow paths. Plain
    /// Cell<bool>: written by interrupted code, read by the handler;
    /// no allocation/lock on either side (sig_atomic_t parity, and
    /// the reason it must not be a RefCell/Mutex).
    pub static FAULT_ARMED: crate::glue::VolCell<bool> = crate::glue::VolCell::new(false);

    /// `g_fault_addr` (memory.c:13): si_addr recorded by the handler
    /// before longjmp; read by the fault-reporting slow paths.
    pub static FAULT_ADDR: crate::glue::VolCell<u64> = crate::glue::VolCell::new(0);

    /// `g_cur_pc` (memory.c:151): current pc for fault diagnostics,
    /// written every interpreter step (interp.c:105).
    pub static CUR_PC: Cell<u64> = Cell::new(0);

    /// `g_handler_stack` (hostcall.c:1394): lazy 8MiB mmap guest stack
    /// (0 = not yet mapped; first use add_regions it). run_guest_fn2
    /// starts at its top.
    pub static HANDLER_STACK: Cell<usize> = Cell::new(0);

    /// `g_imp_stack` (hostcall.c:464): lazy 8MiB mmap guest stack for
    /// ObjC IMP calls (0 = not yet mapped; first use add_regions it).
    pub static IMP_STACK: Cell<usize> = Cell::new(0);

    /// `tl_guestcall_sp_cursor` (hostcall.c:463): bump cursor into
    /// IMP_STACK (0 = uninitialized => top on first frame).
    pub static GUESTCALL_SP_CURSOR: Cell<u64> = Cell::new(0);

    /// `tls_qsort_compar` (hostcall.c:1433): guest comparator fn addr
    /// for the host qsort thunk; set before each qsort call.
    pub static TLS_QSORT_COMPAR: Cell<u64> = Cell::new(0);

    /// `tl_once_depth` (hostcall.c:1438): pthread_once reentrancy
    /// depth on this thread (0 = lock PTHREAD_ONCE_LOCK on entry).
    pub static TL_ONCE_DEPTH: Cell<u32> = Cell::new(0);

    /// `tlv_blocks` + `tlv_blocks_cap` (hostcall.c:1439-1440): per-image
    /// TLV blocks by image_id (0 = not yet bootstrapped on this
    /// thread); Vec grows to image_id+1 exactly as the realloc loop did.
    /// Block addresses are mmap'd guest regions, never freed. Extract
    /// the usize, drop the borrow, THEN run init funcs (reentrancy).
    pub static TLV_BLOCKS: RefCell<Vec<usize>> = RefCell::new(Vec::new());

    /// `tls_tlv_dtors/ndtors/cap` (hostcall.c:1467-1468): LIFO stack of
    /// __cxa_thread_atexit registrations for this thread. Drain: pop
    /// under borrow, run handler unborrowed.
    pub static TLS_TLV_DTORS: RefCell<Vec<TlvDtor>> = RefCell::new(Vec::new());

    /// `g_dl_error[512]` (hostcall.c:1479): TLS storage itself is the
    /// buffer whose address is handed to the guest by dlerror, so it
    /// must be a fixed thread_local array, not a per-call allocation.
    pub static DL_ERROR: RefCell<[u8; DL_ERROR_SIZE]> = RefCell::new([0; DL_ERROR_SIZE]);

    /// `tls_res_addr` (interp.c:821): exclusive-monitor reservation
    /// address for this thread (0 = none; LDXR sets, STXR clears).
    pub static TLS_RES_ADDR: Cell<u64> = Cell::new(0);

    /// `tls_res_gen` (interp.c:821): STORE_GEN snapshot at LDXR; STXR
    /// succeeds only if it still equals STORE_GEN.
    pub static TLS_RES_GEN: Cell<u64> = Cell::new(0);
}
