//! Amdora tl — Rust port assembled from the slice modules in
//! `rust-port/` (see rust-port/100-integration-plan.md). Each slice
//! is included as its own module via #[path]; cross-slice calls go
//! through the extern "C" declarations the slices carry.

#[path = "../rust-port/01-interp-loop.rs"]
pub mod s01;

#[path = "../rust-port/02-interp-dp-imm.rs"]
pub mod s02;

#[path = "../rust-port/03-interp-dp-shift.rs"]
pub mod s03;

#[path = "../rust-port/04-interp-dp1.rs"]
pub mod s04;

#[path = "../rust-port/05-interp-dp2.rs"]
pub mod s05;

#[path = "../rust-port/06-interp-dp3.rs"]
pub mod s06;

#[path = "../rust-port/07-interp-bitfield.rs"]
pub mod s07;

#[path = "../rust-port/08-interp-branch.rs"]
pub mod s08;

#[path = "../rust-port/09-interp-hint-sys.rs"]
pub mod s09;

#[path = "../rust-port/10-interp-ldst-imm.rs"]
pub mod s10;

#[path = "../rust-port/11-interp-ldst-pair.rs"]
pub mod s11;

#[path = "../rust-port/12-interp-ldst-reg.rs"]
pub mod s12;

#[path = "../rust-port/13-interp-atomics.rs"]
pub mod s13;

#[path = "../rust-port/14-interp-fp-dp1.rs"]
pub mod s14;

#[path = "../rust-port/15-interp-fp-dp2.rs"]
pub mod s15;

#[path = "../rust-port/16-interp-fp-dp3.rs"]
pub mod s16;

#[path = "../rust-port/17-interp-fp-cmp.rs"]
pub mod s17;

#[path = "../rust-port/18-interp-fmov-transfers.rs"]
pub mod s18;

#[path = "../rust-port/19-neon-ldst-single.rs"]
pub mod s19;

#[path = "../rust-port/20-neon-ldst-pair.rs"]
pub mod s20;

#[path = "../rust-port/21-neon-three-same-logic.rs"]
pub mod s21;

#[path = "../rust-port/22-neon-three-same-arith.rs"]
pub mod s22;

#[path = "../rust-port/23-neon-three-same-shift.rs"]
pub mod s23;

#[path = "../rust-port/24-neon-three-diff.rs"]
pub mod s24;

#[path = "../rust-port/25-neon-by-elem.rs"]
pub mod s25;

#[path = "../rust-port/26-neon-extract-permute.rs"]
pub mod s26;

#[path = "../rust-port/27-neon-movi.rs"]
pub mod s27;

#[path = "../rust-port/28-neon-vec-fp.rs"]
pub mod s28;

#[path = "../rust-port/29-neon-vec-fp-conv.rs"]
pub mod s29;

#[path = "../rust-port/30-neon-narrow-wide.rs"]
pub mod s30;

#[path = "../rust-port/31-neon-tbl-aes.rs"]
pub mod s31;

#[path = "../rust-port/32-neon-ldst-struct.rs"]
pub mod s32;

#[path = "../rust-port/33-neon-reduce.rs"]
pub mod s33;

#[path = "../rust-port/34-neon-dup-ins.rs"]
pub mod s34;

#[path = "../rust-port/35-neon-more-shifts.rs"]
pub mod s35;

#[path = "../rust-port/36-loader-macho.rs"]
pub mod s36;

#[path = "../rust-port/37-loader-map.rs"]
pub mod s37;

#[path = "../rust-port/38-loader-chained.rs"]
pub mod s38;

#[path = "../rust-port/39-loader-binds.rs"]
pub mod s39;

#[path = "../rust-port/40-loader-indirect.rs"]
pub mod s40;

#[path = "../rust-port/41-loader-trie.rs"]
pub mod s41;

#[path = "../rust-port/42-loader-symtab.rs"]
pub mod s42;

#[path = "../rust-port/43-loader-inits.rs"]
pub mod s43;

#[path = "../rust-port/44-loader-findlib.rs"]
pub mod s44;

#[path = "../rust-port/45-loader-snapshot.rs"]
pub mod s45;

#[path = "../rust-port/46-loader-deps.rs"]
pub mod s46;

#[path = "../rust-port/47-loader-appbundle.rs"]
pub mod s47;

#[path = "../rust-port/48-loader-info.rs"]
pub mod s48;

#[path = "../rust-port/49-loader-runtime-load.rs"]
pub mod s49;

#[path = "../rust-port/50-loader-prot.rs"]
pub mod s50;

#[path = "../rust-port/51-memory-regions.rs"]
pub mod s51;

#[path = "../rust-port/52-memory-access.rs"]
pub mod s52;

#[path = "../rust-port/53-memory-fault.rs"]
pub mod s53;

#[path = "../rust-port/54-memory-pac.rs"]
pub mod s54;

#[path = "../rust-port/55-memory-stacks.rs"]
pub mod s55;

#[path = "../rust-port/56-memory-regions-cap.rs"]
pub mod s56;

#[path = "../rust-port/57-memory-store-gen.rs"]
pub mod s57;

#[path = "../rust-port/58-memory-mmap-reg.rs"]
pub mod s58;

#[path = "../rust-port/59-resolve-symbol.rs"]
pub mod s59;

#[path = "../rust-port/60-guest-syms.rs"]
pub mod s60;

#[path = "../rust-port/61-dispatch-core.rs"]
pub mod s61;

#[path = "../rust-port/62-printf-fp.rs"]
pub mod s62;

#[path = "../rust-port/63-libm-fp.rs"]
pub mod s63;

#[path = "../rust-port/64-string-layout.rs"]
pub mod s64;

#[path = "../rust-port/65-sret-values.rs"]
pub mod s65;

#[path = "../rust-port/66-fs-path.rs"]
pub mod s66;

#[path = "../rust-port/67-sysctl-stat.rs"]
pub mod s67;

#[path = "../rust-port/68-pthread.rs"]
pub mod s68;

#[path = "../rust-port/69-pthread-once.rs"]
pub mod s69;

#[path = "../rust-port/70-tls-bootstrap.rs"]
pub mod s70;

#[path = "../rust-port/71-atexit.rs"]
pub mod s71;

#[path = "../rust-port/72-dlopen.rs"]
pub mod s72;

#[path = "../rust-port/73-execpath-dyld.rs"]
pub mod s73;

#[path = "../rust-port/74-mmap-intercept.rs"]
pub mod s74;

#[path = "../rust-port/75-errno-time.rs"]
pub mod s75;

#[path = "../rust-port/76-gcd-blocks.rs"]
pub mod s76;

#[path = "../rust-port/77-guest-call.rs"]
pub mod s77;

#[path = "../rust-port/78-signals-current.rs"]
pub mod s78;

#[path = "../rust-port/79-objc-sel.rs"]
pub mod s79;

#[path = "../rust-port/80-objc-msgsend-host.rs"]
pub mod s80;

#[path = "../rust-port/81-objc-guest-dispatch.rs"]
pub mod s81;

#[path = "../rust-port/82-objc-alloc.rs"]
pub mod s82;

#[path = "../rust-port/83-objc-mirror.rs"]
pub mod s83;

#[path = "../rust-port/84-objc-proxy.rs"]
pub mod s84;

#[path = "../rust-port/85-objc-forwarding.rs"]
pub mod s85;

#[path = "../rust-port/86-objc-trampoline-handler.rs"]
pub mod s86;

#[path = "../rust-port/87-objc-trampoline-asm.rs"]
pub mod s87;

#[path = "../rust-port/88-objc-classreg.rs"]
pub mod s88;

#[path = "../rust-port/89-objc-weak-retain.rs"]
pub mod s89;

#[path = "../rust-port/90-objc-getclass.rs"]
pub mod s90;

#[path = "../rust-port/91-objc-rt-init.rs"]
pub mod s91;

#[path = "../rust-port/92-host-gate-asm.rs"]
pub mod s92;

#[path = "../rust-port/93-main-cli.rs"]
pub mod s93;

#[path = "../rust-port/94-main-runmode.rs"]
pub mod s94;

#[path = "../rust-port/95-types-cpu.rs"]
pub mod s95;

#[path = "../rust-port/96-cargo-scaffold.rs"]
pub mod s96;

#[path = "../rust-port/97-makefile-cargo.rs"]
pub mod s97;

#[path = "../rust-port/98-globals.rs"]
pub mod s98;

#[path = "../rust-port/99-ffi-decls.rs"]
pub mod s99;

#[path = "glue.rs"]
pub mod glue;
