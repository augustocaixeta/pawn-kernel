use super::{Component, SemanticVersion, StringView};

pub const EMPTY_BASES: usize = 2;
pub const LOGGER_OFFSET: usize = 72;

pub mod method {
    pub const COMPONENT_SUPPORTED_VERSION: usize = 5;
    pub const COMPONENT_NAME: usize = 6;
    pub const COMPONENT_VERSION: usize = 8;
    pub const COMPONENT_ON_LOAD: usize = 9;
    pub const COMPONENT_ON_INIT: usize = 10;
    pub const COMPONENT_COUNT: usize = 16;
    pub const CORE_EVENTS: usize = 8;
    pub const LOGGER_PRINT_UTF8: usize = 4;
    pub const COMPONENTS_QUERY: usize = 5;
    pub const PAWN_EVENTS: usize = 16;
    pub const PAWN_FUNCTIONS: usize = 17;
    pub const SCRIPT_AMX: usize = 57;
    pub const EVENTS_ADD_HANDLER: usize = 0;
}

pub unsafe extern "C" fn component_name(
    _component: *const Component,
    result: *mut StringView,
) -> *mut StringView {
    result.write(super::name());
    result
}

pub unsafe extern "C" fn component_version(
    _component: *const Component,
    result: *mut SemanticVersion,
) -> *mut SemanticVersion {
    result.write(super::version());
    result
}

#[cfg(test)]
mod tests {
    use std::ffi::c_void;
    use std::mem::{offset_of, transmute, MaybeUninit};

    use super::super::*;

    #[test]
    fn matches_layout_of_server() {
        assert_eq!(size_of::<Extensions>(), 64);
        assert_eq!(offset_of!(Component, identity), 72);
        assert_eq!(size_of::<Component>(), 80);
    }

    #[test]
    fn describes_itself() {
        type Name = unsafe extern "C" fn(*mut c_void, *mut StringView) -> *mut StringView;

        let component = component() as *mut c_void;
        let mut name = MaybeUninit::uninit();
        unsafe {
            let describe: Name = transmute(method_of(component, 6));
            assert_eq!(describe(component, name.as_mut_ptr()), name.as_mut_ptr());
            assert_eq!(name.assume_init().as_bytes(), NAME.as_bytes());
        }
    }
}
