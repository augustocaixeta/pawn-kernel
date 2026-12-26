#[cfg(not(any(
    all(windows, target_arch = "x86_64", target_env = "msvc"),
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"),
)))]
compile_error!("Pawn Kernel is for the 64-bit server on Windows and Linux");

mod amx;
mod analysis;
mod cache;
mod codegen;
mod emulator;
mod jit;
mod opcode;
mod platform;
mod plugin;
mod runtime;
mod server;
#[cfg(test)]
mod testing;
#[cfg(test)]
mod tests;

use amx::{Amx, Exec, Interpreter};
use jit::{Jit, Summary};

#[no_mangle]
pub extern "C" fn ComponentEntryPoint() -> *mut server::Component {
    server::component()
}

/// # Safety
///
/// `amx` is a loaded script that runs no function, and `exec` is its `amx_Exec`.
#[no_mangle]
pub unsafe extern "C" fn jit_attach(
    amx: *mut Amx,
    exec: Exec,
    threads: u32,
    baseline_share: u32,
    summary: *mut Summary,
) -> *mut Jit {
    let mut jit = Jit::new(amx, Interpreter { exec, callback: (*amx).callback });
    summary.write(jit.compile(threads.max(1) as usize, baseline_share));
    jit.install();
    Box::into_raw(jit)
}

/// # Safety
///
/// `jit` is attached.
#[no_mangle]
pub unsafe extern "C" fn jit_is_outdated(jit: *const Jit) -> bool {
    (*jit).is_outdated()
}

/// # Safety
///
/// `jit` is attached, and its script runs no function.
#[no_mangle]
pub unsafe extern "C" fn jit_detach(jit: *mut Jit) {
    Box::from_raw(jit).uninstall();
}
