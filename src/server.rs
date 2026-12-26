#[cfg_attr(windows, path = "server/windows.rs")]
#[cfg_attr(target_os = "linux", path = "server/linux.rs")]
mod abi;

use std::cell::RefCell;
use std::ffi::{c_char, c_void, CString};
use std::mem::{self, transmute};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr;
use std::sync::atomic::{AtomicPtr, Ordering};

use abi::method;

use crate::amx::{Amx, Callback, Exec, Interpreter};
use crate::plugin::Plugin;

const NAME: &str = "Pawn Kernel";
const UID: u64 = 0x5B0C_7E21_94AD_63F8;
const PAWN_UID: u64 = 0x7890_6CD9_F19C_36A6;
const SDK_VERSION: i32 = 1;

const AMX_EXPORT_CALLBACK: usize = 4;
const AMX_EXPORT_EXEC: usize = 7;
const LOWEST_PRIORITY: i8 = 127;

static CORE: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());

thread_local! {
    static PLUGIN: RefCell<Option<Plugin>> = const { RefCell::new(None) };
}

struct Methods<const COUNT: usize>([*const (); COUNT]);

unsafe impl<const COUNT: usize> Sync for Methods<COUNT> {}

#[repr(transparent)]
struct Object<const COUNT: usize>(&'static Methods<COUNT>);

static TICK_HANDLER: Object<1> = Object(&Methods([on_tick as *const ()]));
static SCRIPT_HANDLER: Object<2> = Object(&Methods([on_load as *const (), on_unload as *const ()]));

static COMPONENT_METHODS: Methods<{ method::COMPONENT_COUNT }> = Methods(component_methods());

const fn component_methods() -> [*const (); method::COMPONENT_COUNT] {
    let mut methods = [nothing as *const (); method::COMPONENT_COUNT];
    methods[method::COMPONENT_SUPPORTED_VERSION] = supported_version as *const ();
    methods[method::COMPONENT_NAME] = abi::component_name as *const ();
    methods[method::COMPONENT_VERSION] = abi::component_version as *const ();
    methods[method::COMPONENT_ON_LOAD] = on_core as *const ();
    methods[method::COMPONENT_ON_INIT] = on_components as *const ();
    methods
}

#[repr(C)]
pub struct Component {
    methods: &'static Methods<{ method::COMPONENT_COUNT }>,
    extensions: Extensions,
    identity: Object<1>,
}

/// Empty `robin_hood::unordered_flat_map`, whose pointers lead to its own mask.
#[repr(C, align(8))]
struct Extensions {
    bases: [u32; abi::EMPTY_BASES],
    hash_multiplier: u64,
    values: *const usize,
    info: *const usize,
    elements: usize,
    mask: usize,
    max_elements: usize,
    info_increment: u32,
    info_hash_shift: u32,
}

#[repr(C)]
struct StringView {
    text: *const u8,
    length: usize,
}

#[repr(C)]
struct SemanticVersion {
    major: u8,
    minor: u8,
    patch: u8,
    prerelease: u16,
}

impl StringView {
    #[cfg(test)]
    unsafe fn as_bytes(&self) -> &[u8] {
        std::slice::from_raw_parts(self.text, self.length)
    }
}

fn name() -> StringView {
    StringView { text: NAME.as_ptr(), length: NAME.len() }
}

fn version() -> SemanticVersion {
    let part = |text: &str| text.parse().unwrap_or(0);
    SemanticVersion {
        major: part(env!("CARGO_PKG_VERSION_MAJOR")),
        minor: part(env!("CARGO_PKG_VERSION_MINOR")),
        patch: part(env!("CARGO_PKG_VERSION_PATCH")),
        prerelease: 0,
    }
}

pub fn component() -> *mut Component {
    let extensions = Extensions {
        bases: [0; abi::EMPTY_BASES],
        hash_multiplier: 0xC4CE_B9FE_1A85_EC53,
        values: ptr::null(),
        info: ptr::null(),
        elements: 0,
        mask: 0,
        max_elements: 0,
        info_increment: 32,
        info_hash_shift: 0,
    };
    let component = Box::leak(Box::new(Component {
        methods: &COMPONENT_METHODS,
        extensions,
        identity: Object(&Methods([component_id as *const ()])),
    }));
    component.extensions.values = &component.extensions.mask;
    component.extensions.info = &component.extensions.mask;
    component
}

pub fn log(text: &str) {
    type Print = unsafe extern "C" fn(*mut c_void, *const c_char, ...);

    let core = CORE.load(Ordering::Relaxed);
    let Ok(line) = CString::new(format!("[{NAME}] {text}")) else {
        return;
    };
    if !core.is_null() {
        unsafe {
            let logger = core.byte_add(abi::LOGGER_OFFSET);
            let print: Print = transmute(method_of(logger, method::LOGGER_PRINT_UTF8));
            print(logger, c"%s".as_ptr(), line.as_ptr());
        }
    }
}

unsafe fn method_of(object: *mut c_void, position: usize) -> *const () {
    *(*(object as *const *const *const ())).add(position)
}

unsafe fn get(object: *mut c_void, position: usize) -> *mut c_void {
    let method: unsafe extern "C" fn(*mut c_void) -> *mut c_void =
        transmute(method_of(object, position));
    method(object)
}

unsafe fn add_handler<const COUNT: usize>(events: *mut c_void, handler: &'static Object<COUNT>) {
    let add: unsafe extern "C" fn(*mut c_void, *const Object<COUNT>, i8) -> bool =
        transmute(method_of(events, method::EVENTS_ADD_HANDLER));
    add(events, handler, LOWEST_PRIORITY);
}

fn with_plugin(work: impl FnOnce(&mut Plugin)) {
    let work = || PLUGIN.with_borrow_mut(|plugin| plugin.as_mut().map(work));
    if catch_unwind(AssertUnwindSafe(work)).is_err() {
        mem::forget(PLUGIN.take());
        log("stopped by a defect, please report it");
    }
}

unsafe extern "C" fn nothing() -> usize {
    0
}

unsafe extern "C" fn component_id(_identity: *const c_void) -> u64 {
    UID
}

unsafe extern "C" fn supported_version(_component: *const Component) -> i32 {
    SDK_VERSION
}

unsafe extern "C" fn on_core(_component: *mut Component, core: *mut c_void) {
    CORE.store(core, Ordering::Relaxed);
}

unsafe extern "C" fn on_components(_component: *mut Component, components: *mut c_void) {
    let query: unsafe extern "C" fn(*mut c_void, u64) -> *mut c_void =
        transmute(method_of(components, method::COMPONENTS_QUERY));
    let pawn = query(components, PAWN_UID);
    if pawn.is_null() {
        return log("there is no Pawn component to compile scripts for");
    }

    let functions = get(pawn, method::PAWN_FUNCTIONS) as *const *const ();
    let exec: Exec = transmute(*functions.add(AMX_EXPORT_EXEC));
    let callback: Callback = transmute(*functions.add(AMX_EXPORT_CALLBACK));
    PLUGIN.set(Some(Plugin::new(Interpreter { exec, callback })));
    add_handler(get(pawn, method::PAWN_EVENTS), &SCRIPT_HANDLER);
    add_handler(get(CORE.load(Ordering::Relaxed), method::CORE_EVENTS), &TICK_HANDLER);
}

unsafe extern "C" fn on_tick(_handler: *const Object<1>, _elapsed: i64, _now: i64) {
    with_plugin(|plugin| unsafe { plugin.tick() });
}

unsafe extern "C" fn on_load(_handler: *const Object<2>, script: *mut c_void) {
    with_plugin(|plugin| plugin.add(get(script, method::SCRIPT_AMX) as *mut Amx));
}

unsafe extern "C" fn on_unload(_handler: *const Object<2>, script: *mut c_void) {
    with_plugin(|plugin| unsafe { plugin.remove(get(script, method::SCRIPT_AMX) as *mut Amx) });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::INTERPRETER;

    #[test]
    fn is_found_by_its_identity() {
        let component = unsafe { &*component() };
        let id: unsafe extern "C" fn(*const c_void) -> u64 =
            unsafe { transmute(component.identity.0 .0[0]) };
        assert_eq!(unsafe { id(ptr::null()) }, UID);
    }

    #[test]
    fn stops_after_a_panic() {
        PLUGIN.set(Some(Plugin::new(INTERPRETER)));
        with_plugin(|_| panic!("on purpose"));
        assert!(PLUGIN.take().is_none());
    }

    #[test]
    fn starts_without_extensions() {
        let component = unsafe { &*component() };
        assert_eq!(component.extensions.values, &raw const component.extensions.mask);
        assert_eq!(component.extensions.info, &raw const component.extensions.mask);
    }
}
