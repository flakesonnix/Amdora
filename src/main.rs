//! Binary entry: argv is forwarded to slice 93's C-ABI adapter, which
//! implements the C main() mode dispatch (argv0/subcommand forms).

use std::ffi::c_int;

fn main() {
    let argv: Vec<std::ffi::CString> = std::env::args_os()
        .map(|a| std::ffi::CString::new(a.to_string_lossy().into_owned()).unwrap())
        .collect();
    let mut ptrs: Vec<*mut std::ffi::c_char> =
        argv.iter().map(|a| a.as_ptr() as *mut std::ffi::c_char).collect();
    ptrs.push(std::ptr::null_mut());
    let argc = (ptrs.len() - 1) as c_int;
    let code = unsafe { amdora_tl::s93::tl_main_c(argc, ptrs.as_mut_ptr()) };
    std::process::exit(code);
}
