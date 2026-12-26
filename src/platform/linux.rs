use std::mem::MaybeUninit;
use std::ptr;

use cranelift_codegen::gimli::write::{
    Address, CallFrameInstruction, CommonInformationEntry, EhFrame, EndianVec, FrameTable, Writer,
};
use cranelift_codegen::gimli::{Encoding, Format, LittleEndian, X86_64};
use cranelift_codegen::isa::unwind::UnwindInfo;

use crate::codegen::MachineCode;

const COMPILER_NICENESS: i32 = 5;
/// For systems without `/proc`, where the end of the stack is unknown.
const SURE_STACK: usize = 1 << 20;

extern "C" {
    fn __register_frame(table: *const u8);
    fn __deregister_frame(table: *const u8);
}

pub fn reserve(size: usize) -> *mut u8 {
    let kind = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
    let start = unsafe { libc::mmap(ptr::null_mut(), size, libc::PROT_NONE, kind, -1, 0) };
    assert_ne!(start, libc::MAP_FAILED, "no address space for compiled code");
    start as *mut u8
}

pub unsafe fn write_code(start: *mut u8, code: &[u8]) {
    let protect = |access| libc::mprotect(start as *mut _, code.len(), access) == 0;
    assert!(protect(libc::PROT_READ | libc::PROT_WRITE), "no memory for {} bytes", code.len());
    start.copy_from_nonoverlapping(code.as_ptr(), code.len());
    assert!(protect(libc::PROT_READ | libc::PROT_EXEC), "the system refuses to run new code");
}

pub unsafe fn release(start: *mut u8, size: usize) {
    libc::munmap(start as *mut _, size);
}

pub struct UnwindTable(Vec<u8>);

impl UnwindTable {
    pub fn new<'a>(
        cache: *const u8,
        functions: impl Iterator<Item = (usize, &'a MachineCode)>,
        _place: impl FnMut(&[u8]) -> usize,
    ) -> Self {
        let mut table = FrameTable::default();
        let common = table.add_cie(on_entry());
        for (offset, code) in functions {
            if let Some(UnwindInfo::SystemV(info)) = &code.unwind {
                let address = Address::Constant((cache as usize + offset) as u64);
                table.add_fde(common, info.to_fde(address));
            }
        }

        let mut section = EhFrame(EndianVec::new(LittleEndian));
        table.write_eh_frame(&mut section).expect("the addresses are known");
        section.write_u32(0).expect("the section grows");
        Self(section.0.into_vec())
    }

    pub unsafe fn register(&self) {
        __register_frame(self.0.as_ptr());
    }

    pub unsafe fn unregister(&self) {
        __deregister_frame(self.0.as_ptr());
    }
}

fn on_entry() -> CommonInformationEntry {
    let encoding = Encoding { address_size: 8, format: Format::Dwarf32, version: 1 };
    let mut entry = CommonInformationEntry::new(encoding, 1, -8, X86_64::RA);
    entry.add_instruction(CallFrameInstruction::Cfa(X86_64::RSP, 8));
    entry.add_instruction(CallFrameInstruction::Offset(X86_64::RA, -8));
    entry
}

pub fn stack_start() -> usize {
    let mut attributes = MaybeUninit::uninit();
    let (mut start, mut size) = (ptr::null_mut(), 0);
    unsafe {
        if libc::pthread_getattr_np(libc::pthread_self(), attributes.as_mut_ptr()) != 0 {
            return &raw const size as usize - SURE_STACK;
        }
        libc::pthread_attr_getstack(attributes.as_ptr(), &mut start, &mut size);
        libc::pthread_attr_destroy(attributes.as_mut_ptr());
    }
    start as usize
}

pub fn lower_priority() {
    unsafe { libc::nice(COMPILER_NICENESS) };
}
