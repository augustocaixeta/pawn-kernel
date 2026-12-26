#[cfg_attr(windows, path = "platform/windows.rs")]
#[cfg_attr(target_os = "linux", path = "platform/linux.rs")]
mod system;

pub use system::*;

const STACK_FOR_NATIVES: usize = 256 * 1024;

pub fn stack_limit() -> *const u8 {
    (stack_start() + STACK_FOR_NATIVES) as *const u8
}
