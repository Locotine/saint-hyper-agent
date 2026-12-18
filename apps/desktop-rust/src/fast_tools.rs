// FILE: fast_tools.rs
// Purpose: Re-export the shared `saint-fast-tools` crate so `saint_desktop_lib::fast_tools`
//          and `fast_tools_host` keep full API compatibility while sharing one implementation
//          with `crates/saint-server`.

pub use saint_fast_tools::*;
