# toasty_cake_reload

A tiny, **zero-dependency** Rust crate for hot-reloading `.dylib` plugins on **macOS**.

- No `libloading`, no `notify`, no `rand`, no `libc` crate — just `std` and raw `extern "C"` bindings to the dynamic linker that ships with macOS.
- Detects when the source `.dylib` changes on disk (polling its mtime).
- Copies the changed `.dylib` to a unique path (random hex suffix) before each load, so `dlopen` is forced to actually re-read the file instead of returning a cached handle.
- Cleans up old copies on reload and on drop.

## Why copy with a random suffix?

On macOS, `dlopen(path, ...)` is keyed by the resolved path. If you re-`dlopen`
the same path, even after the file on disk has changed, you often get back the
**same cached handle** (and the same old code). Copying the freshly-built
`.dylib` to `libfoo.<random-hex>.dylib` and `dlopen`-ing that unique path
bypasses the cache and guarantees the new code is mapped in.

## Usage

```rust
use toasty_cake_reload::{HotReload, Symbol};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut reloader = HotReload::new("target/debug/examples/libplugin.dylib")?;

    loop {
        // Re-fetch the symbol after every potential reload — the old function
        // pointer becomes invalid as soon as the previous handle is closed.
        let add: Symbol<unsafe extern "C" fn(i32, i32) -> i32> =
            unsafe { reloader.get(b"add")? };
        let n = unsafe { add(2, 3) };
        println!("add(2, 3) = {n}");

        std::thread::sleep(std::time::Duration::from_secs(1));

        if reloader.check_and_reload()? {
            println!("-> reloaded");
        }
    }
}
```

## Building the included example

```bash
# 1. Build the plugin .dylib
cargo rustc --example plugin --crate-type=cdylib

# (Cargo will emit it at target/debug/examples/libplugin.dylib)

# 2. Run the host (in another terminal)
cargo run --example host

# 3. Edit examples/plugin.rs, then rebuild step 1.
#    The host will pick up the new code within ~1 second.
```

## Public API

```rust
pub struct HotReload { /* … */ }
pub struct Symbol<T> { /* … */ }
pub enum Error { /* Io, Dlopen, Dlsym, NotMacOs */ }

impl HotReload {
    pub fn new<P: AsRef<Path>>(source: P) -> Result<Self, Error>;
    pub fn check_and_reload(&mut self) -> Result<bool, Error>;
    pub fn force_reload(&mut self) -> Result<(), Error>;
    pub unsafe fn get<T>(&self, symbol: &[u8]) -> Result<Symbol<T>, Error>;
    pub fn source_path(&self) -> &Path;
    pub fn loaded_path(&self) -> &Path;
}
```

## Safety

Hot-reloading native code is intrinsically unsafe. In particular:

- **Never hold a `Symbol<T>` (or any pointer into the dylib) across a reload.**
  Re-fetch with `get()` after `check_and_reload()` returns `Ok(true)`.
- Any data still owned by the old `.dylib` (heap allocations made by its
  allocator, statics, thread-local destructors, etc.) becomes undefined behavior
  after the old handle is closed. Design your plugin boundary so the host owns
  long-lived state.
- This crate only supports macOS. Calling it on other platforms returns
  `Error::NotMacOs` from `HotReload::new`.

## License

Dual-licensed under MIT or Apache-2.0, at your option.
