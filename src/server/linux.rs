use super::{Component, SemanticVersion, StringView};

pub const EMPTY_BASES: usize = 0;
pub const LOGGER_OFFSET: usize = 64;

/// Every destructor takes two entries.
pub mod method {
    pub const COMPONENT_SUPPORTED_VERSION: usize = 6;
    pub const COMPONENT_NAME: usize = 7;
    pub const COMPONENT_VERSION: usize = 9;
    pub const COMPONENT_ON_LOAD: usize = 10;
    pub const COMPONENT_ON_INIT: usize = 11;
    pub const COMPONENT_COUNT: usize = 17;
    pub const CORE_EVENTS: usize = 9;
    pub const LOGGER_PRINT_UTF8: usize = 4;
    pub const COMPONENTS_QUERY: usize = 6;
    pub const PAWN_EVENTS: usize = 18;
    pub const PAWN_FUNCTIONS: usize = 19;
    pub const SCRIPT_AMX: usize = 57;
    pub const EVENTS_ADD_HANDLER: usize = 0;
}

pub unsafe extern "C" fn component_name(_component: *const Component) -> StringView {
    super::name()
}

pub unsafe extern "C" fn component_version(_component: *const Component) -> SemanticVersion {
    super::version()
}

#[cfg(test)]
mod tests {
    use std::ffi::c_void;
    use std::mem::{offset_of, transmute};

    use super::super::*;

    #[test]
    fn matches_layout_of_server() {
        assert_eq!(size_of::<Extensions>(), 56);
        assert_eq!(offset_of!(Component, identity), 64);
        assert_eq!(size_of::<Component>(), 72);
    }

    #[test]
    fn describes_itself() {
        type Name = unsafe extern "C" fn(*mut c_void) -> StringView;

        let component = component() as *mut c_void;
        unsafe {
            let describe: Name = transmute(method_of(component, 7));
            assert_eq!(describe(component).as_bytes(), NAME.as_bytes());
        }
    }
}
