use std::collections::HashMap;

use crate::codegen::{MachineCode, Unit};
use crate::platform::{self, UnwindTable};

/// Keeps every function within reach of a 32-bit displacement.
const CAPACITY: usize = 1 << 29;
const PAGE: usize = 4096;
const CODE_ALIGNMENT: usize = 16;
const INT3: u8 = 0xCC;

pub struct CodeCache {
    start: *mut u8,
    used: usize,
    optimized_offsets: HashMap<u32, usize>,
    unwind_tables: Vec<UnwindTable>,
}

impl CodeCache {
    pub fn new() -> Self {
        Self {
            start: platform::reserve(CAPACITY),
            used: 0,
            optimized_offsets: HashMap::new(),
            unwind_tables: Vec::new(),
        }
    }

    pub fn add(&mut self, units: &[Unit], codes: &[MachineCode]) -> Vec<usize> {
        let first = self.used;
        let mut image = Vec::new();
        let mut place = |bytes: &[u8], alignment: usize| {
            image.resize(image.len().next_multiple_of(alignment), INT3);
            image.extend(bytes);
            first + image.len() - bytes.len()
        };
        let mut offsets = Vec::new();
        for code in codes {
            offsets.push(place(&code.bytes, code.alignment.max(CODE_ALIGNMENT)));
        }
        let placed = offsets.iter().copied().zip(codes);
        let unwind_table =
            UnwindTable::new(self.start, placed, |bytes| place(bytes, align_of::<u32>()));
        for (unit, &offset) in units.iter().zip(&offsets) {
            if let Unit::Optimized(address) = unit {
                self.optimized_offsets.insert(*address, offset);
            }
        }
        for (code, offset) in codes.iter().zip(&offsets) {
            for (at, target) in &code.calls {
                let at = offset + at;
                let end = at + size_of::<i32>();
                let distance = self.optimized_offsets[target] as i32 - end as i32;
                image[at - first..end - first].copy_from_slice(&distance.to_le_bytes());
            }
        }

        self.used = (first + image.len()).next_multiple_of(PAGE);
        assert!(self.used <= CAPACITY, "too much compiled code");
        unsafe {
            platform::write_code(self.start.add(first), &image);
            unwind_table.register();
        }
        self.unwind_tables.push(unwind_table);
        offsets.iter().map(|offset| self.start as usize + offset).collect()
    }
}

impl Drop for CodeCache {
    fn drop(&mut self) {
        unsafe {
            for table in &self.unwind_tables {
                table.unregister();
            }
            platform::release(self.start, CAPACITY);
        }
    }
}
