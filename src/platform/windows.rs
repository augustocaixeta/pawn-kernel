use std::ffi::c_void;
use std::ptr;

use cranelift_codegen::isa::unwind::UnwindInfo;

use crate::codegen::MachineCode;

const MEM_COMMIT: u32 = 0x1000;
const MEM_RESERVE: u32 = 0x2000;
const MEM_RELEASE: u32 = 0x8000;
const PAGE_READWRITE: u32 = 0x04;
const PAGE_EXECUTE_READ: u32 = 0x20;
const THREAD_PRIORITY_BELOW_NORMAL: i32 = -1;

#[link(name = "kernel32")]
extern "system" {
    fn VirtualAlloc(address: *mut u8, size: usize, kind: u32, protection: u32) -> *mut u8;
    fn VirtualProtect(address: *mut u8, size: usize, protection: u32, old: *mut u32) -> i32;
    fn VirtualFree(address: *mut u8, size: usize, kind: u32) -> i32;
    fn RtlAddFunctionTable(table: *const RuntimeFunction, count: u32, base: *const u8) -> u8;
    fn RtlDeleteFunctionTable(table: *const RuntimeFunction) -> u8;
    fn GetCurrentThreadStackLimits(low: *mut usize, high: *mut usize);
    fn GetCurrentThread() -> *mut c_void;
    fn SetThreadPriority(thread: *mut c_void, priority: i32) -> i32;
}

pub fn reserve(size: usize) -> *mut u8 {
    let start = unsafe { VirtualAlloc(ptr::null_mut(), size, MEM_RESERVE, PAGE_READWRITE) };
    assert!(!start.is_null(), "no address space for compiled code");
    start
}

pub unsafe fn write_code(start: *mut u8, code: &[u8]) {
    let pages = VirtualAlloc(start, code.len(), MEM_COMMIT, PAGE_READWRITE);
    assert!(!pages.is_null(), "no memory for {} bytes of code", code.len());
    pages.copy_from_nonoverlapping(code.as_ptr(), code.len());
    VirtualProtect(pages, code.len(), PAGE_EXECUTE_READ, &mut 0);
}

pub unsafe fn release(start: *mut u8, _size: usize) {
    VirtualFree(start, 0, MEM_RELEASE);
}

#[repr(C)]
struct RuntimeFunction {
    start: u32,
    end: u32,
    unwind: u32,
}

pub struct UnwindTable {
    cache: *const u8,
    functions: Vec<RuntimeFunction>,
}

impl UnwindTable {
    pub fn new<'a>(
        cache: *const u8,
        functions: impl Iterator<Item = (usize, &'a MachineCode)>,
        mut place: impl FnMut(&[u8]) -> usize,
    ) -> Self {
        let functions = functions.filter_map(|(offset, code)| {
            let Some(UnwindInfo::WindowsX64(info)) = &code.unwind else {
                return None;
            };
            let mut bytes = vec![0; info.emit_size()];
            info.emit(&mut bytes);
            Some(RuntimeFunction {
                start: offset as u32,
                end: (offset + code.bytes.len()) as u32,
                unwind: place(&bytes) as u32,
            })
        });
        Self { cache, functions: functions.collect() }
    }

    pub unsafe fn register(&self) {
        RtlAddFunctionTable(self.functions.as_ptr(), self.functions.len() as u32, self.cache);
    }

    pub unsafe fn unregister(&self) {
        RtlDeleteFunctionTable(self.functions.as_ptr());
    }
}

pub fn stack_start() -> usize {
    let (mut low, mut high) = (0, 0);
    unsafe { GetCurrentThreadStackLimits(&mut low, &mut high) };
    low
}

pub fn lower_priority() {
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
}
