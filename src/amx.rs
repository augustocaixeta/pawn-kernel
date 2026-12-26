use std::ffi::{c_long, c_void};
use std::slice;

pub const CELL: i32 = 4;
/// `STKMARGIN` from `amx.c`, in bytes.
pub const STACK_MARGIN: i32 = 64;

pub mod error {
    pub const EXIT: i32 = 1;
    pub const STACK: i32 = 3;
    pub const BOUNDS: i32 = 4;
    pub const MEMORY: i32 = 5;
    pub const INSTRUCTION: i32 = 6;
    pub const STACK_LOW: i32 = 7;
    pub const HEAP_LOW: i32 = 8;
    pub const DIVIDE: i32 = 11;
    pub const SLEEP: i32 = 12;
}

pub type Exec = unsafe extern "C" fn(*mut Amx, *mut i32, i32) -> i32;
pub type Callback = unsafe extern "C" fn(*mut Amx, i32, *mut i32, *mut i32) -> i32;
pub type Debug = unsafe extern "C" fn(*mut Amx) -> i32;

#[derive(Clone, Copy)]
pub struct Interpreter {
    pub exec: Exec,
    pub callback: Callback,
}

pub const AMX_FLAG_DEBUG: u16 = 2;

#[repr(C, packed)]
pub struct Amx {
    pub base: *mut u8,
    pub data: *mut u8,
    pub callback: Callback,
    pub debug: Option<Debug>,
    pub cip: i32,
    pub frm: i32,
    pub hea: i32,
    pub hlw: i32,
    pub stk: i32,
    pub stp: i32,
    pub flags: i32,
    pub user_tags: [c_long; 4],
    pub user_data: [*mut c_void; 4],
    pub error: i32,
    pub param_count: i32,
    pub pri: i32,
    pub alt: i32,
    pub reset_stk: i32,
    pub reset_hea: i32,
    pub sysreq_d: i32,
}

#[repr(C)]
struct AmxHeader {
    size: i32,
    magic: u16,
    versions: [u8; 2],
    flags: u16,
    entry_size: u16,
    code: i32,
    data: i32,
    heap: i32,
    stack_top: i32,
    main: i32,
    publics: i32,
    natives: i32,
    libraries: i32,
    public_variables: i32,
    tags: i32,
    name_table: i32,
}

pub const TABLE_ENTRY: usize = 8;

#[derive(Clone)]
pub struct Script {
    pub code: Vec<i32>,
    pub entry_points: Vec<u32>,
    pub natives: Vec<String>,
    pub code_offset: i32,
    pub data_offset: i32,
    pub natives_offset: i32,
    pub heap_start: i32,
    pub stack_top: i32,
    pub has_symbols: bool,
}

impl Script {
    pub unsafe fn read(amx: &Amx) -> Self {
        let header = header(amx);
        let publics = (header.publics..header.natives).step_by(TABLE_ENTRY);
        let publics = publics.map(|entry| unsafe { read_cell(amx.base, entry) });
        Self {
            code: code(amx).to_vec(),
            entry_points: publics
                .chain([header.main])
                .filter_map(|entry| entry.try_into().ok())
                .collect(),
            natives: native_names(amx.base, header),
            code_offset: header.code,
            data_offset: header.data,
            natives_offset: header.natives,
            heap_start: header.heap - header.data,
            stack_top: header.stack_top - header.data - CELL,
            has_symbols: header.flags & AMX_FLAG_DEBUG != 0,
        }
    }

    pub fn is_data(&self, address: i32) -> bool {
        (0..self.stack_top).contains(&address)
    }

    pub fn is_image(&self, address: i32) -> bool {
        (-self.data_offset..self.stack_top).contains(&address)
    }

    pub fn has_block(&self, address: i32, bytes: i32) -> bool {
        address >= 0 && bytes >= 0 && address <= self.stack_top - bytes.max(1)
    }

    pub fn has_code_at(&self, address: i32) -> bool {
        (0..self.data_offset - self.code_offset + self.stack_top).contains(&address)
    }
}

unsafe fn header(amx: &Amx) -> &AmxHeader {
    &*(amx.base as *const AmxHeader)
}

unsafe fn read_cell(base: *const u8, offset: i32) -> i32 {
    (base.offset(offset as isize) as *const i32).read_unaligned()
}

pub unsafe fn code(amx: &Amx) -> &[i32] {
    let header = header(amx);
    let start = amx.base.offset(header.code as isize) as *const i32;
    slice::from_raw_parts(start, ((header.data - header.code) / CELL) as usize)
}

pub unsafe fn data(amx: &Amx) -> *mut u8 {
    if amx.data.is_null() {
        amx.base.offset(header(amx).data as isize)
    } else {
        amx.data
    }
}

/// Loading a script overwrites the offsets of the names, which stay in order in their table.
unsafe fn native_names(base: *const u8, header: &AmxHeader) -> Vec<String> {
    let count = (header.libraries - header.natives) as usize / TABLE_ENTRY;
    let end = if header.libraries == header.name_table {
        header.code
    } else {
        read_cell(base, header.libraries + CELL)
    };
    let first_name = header.name_table + size_of::<u16>() as i32;
    let table =
        slice::from_raw_parts(base.offset(first_name as isize), (end - first_name) as usize);
    let length = table.iter().rposition(|&byte| byte != 0).map_or(0, |last| last + 1);
    let names = table[..length].rsplit(|&byte| byte == 0).take(count);
    let mut names: Vec<_> = names.map(|name| String::from_utf8_lossy(name).into_owned()).collect();
    names.reverse();
    names
}
