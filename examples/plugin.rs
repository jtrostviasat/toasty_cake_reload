//! Example plugin compiled as a `cdylib`.
//!
//! Build with:
//!
//! ```bash
//! cargo rustc --example plugin --crate-type=cdylib
//! ```
//!
//! That produces `target/debug/examples/libplugin.dylib` on macOS, which the
//! `host` example loads via [`toasty_cake_reload::HotReload`].
//!
//! Edit the function body, rebuild, and watch the host pick up the change.

/// Returns `a + b`. Edit this and rebuild to test hot-reloading.
#[no_mangle]
pub extern "C" fn add(a: i32, b: i32) -> i32 {
    a + b
}

/// Returns a version tag so the host can show that the new code is loaded.
#[no_mangle]
pub extern "C" fn version() -> i32 {
    1
}
