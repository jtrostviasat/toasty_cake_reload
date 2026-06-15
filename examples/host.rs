//! Example host that hot-reloads the `plugin` example.
//!
//! Build & run:
//!
//! ```bash
//! # Terminal 1: build the plugin dylib (and rebuild it whenever you edit it).
//! cargo rustc --example plugin --crate-type=cdylib
//!
//! # Terminal 2: run the host. It will call add(2, 3) once per second and
//! # automatically pick up new plugin builds.
//! cargo run --example host
//! ```

use std::path::PathBuf;
use std::time::Duration;

use toasty_cake_reload::{HotReload, Symbol};

type AddFn = unsafe extern "C" fn(i32, i32) -> i32;
type VersionFn = unsafe extern "C" fn() -> i32;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Allow the user to override the dylib path; default to the example output.
    let dylib: PathBuf = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("target/debug/examples/libplugin.dylib")
        });

    println!("watching {}", dylib.display());
    let mut reloader = HotReload::new(&dylib)?;
    println!("loaded   {}", reloader.loaded_path().display());

    loop {
        // Always re-fetch symbols after a possible reload.
        let add: Symbol<AddFn> = unsafe { reloader.get(b"add")? };
        let version: Symbol<VersionFn> = unsafe { reloader.get(b"version")? };

        let v = unsafe { version() };
        let r = unsafe { add(2, 3) };
        println!("plugin v{v}: add(2, 3) = {r}");

        // Drop the Symbols before we possibly reload — they would dangle.
        drop(add);
        drop(version);

        std::thread::sleep(Duration::from_secs(1));

        match reloader.check_and_reload() {
            Ok(true) => println!("-> reloaded ({})", reloader.loaded_path().display()),
            Ok(false) => {}
            Err(e) => eprintln!("reload failed: {e}"),
        }
    }
}
