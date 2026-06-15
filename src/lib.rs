//! # toasty_cake_reload
//!
//! A zero-dependency hot-reloader for macOS `.dylib` Rust plugins.
//!
//! See the crate-level `README.md` for an overview and usage example.
//!
//! ## Implementation notes
//!
//! * The dynamic-linker functions (`dlopen`, `dlsym`, `dlclose`, `dlerror`)
//!   live in `libSystem.dylib` on macOS, which is linked into every Rust
//!   binary by default. We declare them with raw `extern "C"` blocks so we
//!   don't need the `libc` crate.
//! * "Random" hex for the unique copy path is produced from a tiny xorshift64
//!   PRNG seeded with `SystemTime` nanoseconds + the address of a stack
//!   variable. This is sufficient for uniqueness, not for cryptography.
//! * Change detection is done by polling `fs::metadata(...).modified()` plus
//!   the file length. No filesystem-watch dependency.

#![deny(unsafe_op_in_unsafe_fn)]

use std::ffi::{c_char, c_int, c_void, CString};
use std::fmt;
use std::fs;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

// ---------------------------------------------------------------------------
// Raw FFI to the macOS dynamic linker. These symbols are exported by
// libSystem.dylib which is linked by default; no `#[link]` attribute needed.
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
extern "C" {
    fn dlopen(filename: *const c_char, flag: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn dlclose(handle: *mut c_void) -> c_int;
    fn dlerror() -> *mut c_char;
}

// dlopen flags (from /usr/include/dlfcn.h on macOS).
#[cfg(target_os = "macos")]
const RTLD_NOW: c_int = 0x2;
#[cfg(target_os = "macos")]
const RTLD_LOCAL: c_int = 0x4;

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Errors that can be produced by [`HotReload`].
#[derive(Debug)]
pub enum Error {
    /// An I/O error occurred (stat, copy, remove, …).
    Io(std::io::Error),
    /// `dlopen` returned NULL. Inner string is the `dlerror()` message.
    Dlopen(String),
    /// `dlsym` returned NULL. Inner string is the `dlerror()` message.
    Dlsym(String),
    /// The symbol name passed to [`HotReload::get`] contained an interior NUL.
    BadSymbolName,
    /// The source path could not be represented as a C string (interior NUL).
    BadSourcePath,
    /// This crate only supports macOS.
    NotMacOs,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "io error: {e}"),
            Error::Dlopen(msg) => write!(f, "dlopen failed: {msg}"),
            Error::Dlsym(msg) => write!(f, "dlsym failed: {msg}"),
            Error::BadSymbolName => write!(f, "symbol name contained an interior NUL byte"),
            Error::BadSourcePath => write!(f, "source path contained an interior NUL byte"),
            Error::NotMacOs => write!(f, "toasty_cake_reload only supports macOS"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

// ---------------------------------------------------------------------------
// Symbol handle
// ---------------------------------------------------------------------------

/// A typed pointer to a symbol inside the currently-loaded dylib.
///
/// `Symbol<T>` derefs to `T` (typically an `unsafe extern "C" fn(...)`).
///
/// # Safety
///
/// The pointer is only valid until the next reload (or until the [`HotReload`]
/// is dropped). **Do not store a `Symbol` across `check_and_reload()` calls.**
pub struct Symbol<T> {
    ptr: *mut c_void,
    _marker: PhantomData<T>,
}

impl<T> Symbol<T> {
    /// Returns the raw `void*` for this symbol.
    pub fn as_raw(&self) -> *mut c_void {
        self.ptr
    }
}

impl<T> std::ops::Deref for Symbol<T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: `Symbol<T>` is sized to `*mut c_void`, which has the same
        // layout as any function pointer or `*const T` on supported platforms.
        // The caller of `HotReload::get` asserted that `T` matches the ABI of
        // the exported symbol.
        unsafe { &*(&self.ptr as *const *mut c_void as *const T) }
    }
}

// `Symbol` is just a pointer — `Send`/`Sync` are the user's responsibility,
// same as `libloading::Symbol`. We deliberately do NOT implement them.

// ---------------------------------------------------------------------------
// HotReload
// ---------------------------------------------------------------------------

/// A handle that owns a copy of a `.dylib` and reloads it when the original
/// file on disk changes.
pub struct HotReload {
    /// The user-supplied `.dylib` we are watching.
    source: PathBuf,
    /// The unique-named copy we actually `dlopen`-ed.
    loaded: PathBuf,
    /// Raw dlopen handle. `null` only between drop steps; otherwise valid.
    handle: *mut c_void,
    /// Last observed (mtime_nanos, len) of `source`, used to detect changes.
    last_seen: (u128, u64),
}

// The dlopen handle is just a pointer to opaque linker state. It is safe to
// move to another thread (the macOS dynamic linker is thread-safe), but
// sharing requires external synchronization, same as `libloading::Library`.
unsafe impl Send for HotReload {}

impl HotReload {
    /// Watch `source` and load an initial copy of it.
    ///
    /// Returns [`Error::NotMacOs`] on non-macOS targets.
    pub fn new<P: AsRef<Path>>(source: P) -> Result<Self, Error> {
        #[cfg(not(target_os = "macos"))]
        {
            let _ = source;
            return Err(Error::NotMacOs);
        }

        #[cfg(target_os = "macos")]
        {
            let source = source.as_ref().to_path_buf();
            let last_seen = stat_signature(&source)?;
            let loaded = copy_with_random_suffix(&source)?;
            let handle = unsafe { dlopen_path(&loaded) }?;
            Ok(HotReload {
                source,
                loaded,
                handle,
                last_seen,
            })
        }
    }

    /// The original `.dylib` path being watched.
    pub fn source_path(&self) -> &Path {
        &self.source
    }

    /// The unique copy that is currently `dlopen`-ed.
    pub fn loaded_path(&self) -> &Path {
        &self.loaded
    }

    /// Look up a symbol in the currently-loaded dylib.
    ///
    /// `symbol` must not contain an interior NUL byte. A trailing NUL is
    /// optional; one will be appended if missing.
    ///
    /// # Safety
    ///
    /// The caller asserts that `T` matches the ABI of the exported symbol
    /// (typically `unsafe extern "C" fn(...) -> ...`). The returned `Symbol`
    /// becomes dangling after the next reload.
    pub unsafe fn get<T>(&self, symbol: &[u8]) -> Result<Symbol<T>, Error> {
        debug_assert_eq!(
            std::mem::size_of::<T>(),
            std::mem::size_of::<*mut c_void>(),
            "Symbol<T> requires T to be pointer-sized (e.g. a function pointer)",
        );

        // Build a NUL-terminated C string. Reject interior NULs.
        let cname = match symbol.last() {
            Some(&0) => CString::from_vec_with_nul(symbol.to_vec())
                .map_err(|_| Error::BadSymbolName)?,
            _ => CString::new(symbol).map_err(|_| Error::BadSymbolName)?,
        };

        // Clear any stale dlerror before calling dlsym, per the man page:
        // a NULL return only means "error" if dlerror() was previously cleared.
        let _ = unsafe { dlerror() };
        let ptr = unsafe { dlsym(self.handle, cname.as_ptr()) };
        if ptr.is_null() {
            // Distinguish "symbol exported as NULL" (legal but pathological)
            // from a real error by checking dlerror().
            let err = unsafe { take_dlerror() };
            if !err.is_empty() {
                return Err(Error::Dlsym(err));
            }
        }
        Ok(Symbol {
            ptr,
            _marker: PhantomData,
        })
    }

    /// Check whether `source` changed on disk; if it did, reload.
    ///
    /// Returns `Ok(true)` if a reload happened.
    pub fn check_and_reload(&mut self) -> Result<bool, Error> {
        let sig = match stat_signature(&self.source) {
            Ok(s) => s,
            // If the file vanished briefly (common during a `cargo build`
            // rename dance) treat it as "no change yet" rather than erroring.
            Err(Error::Io(ref e)) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(false)
            }
            Err(e) => return Err(e),
        };

        if sig == self.last_seen {
            return Ok(false);
        }

        // mtime moved or size changed -> reload.
        self.reload_inner(sig)?;
        Ok(true)
    }

    /// Reload unconditionally, even if the source file didn't change.
    pub fn force_reload(&mut self) -> Result<(), Error> {
        let sig = stat_signature(&self.source)?;
        self.reload_inner(sig)
    }

    fn reload_inner(&mut self, new_sig: (u128, u64)) -> Result<(), Error> {
        // 1. Make a new unique copy of the (new) source.
        let new_loaded = copy_with_random_suffix(&self.source)?;

        // 2. dlopen the new copy.
        let new_handle = match unsafe { dlopen_path(&new_loaded) } {
            Ok(h) => h,
            Err(e) => {
                // Roll back the file copy so we don't leak it on failure.
                let _ = fs::remove_file(&new_loaded);
                return Err(e);
            }
        };

        // 3. Swap in the new handle, then tear down the old one.
        let old_handle = std::mem::replace(&mut self.handle, new_handle);
        let old_loaded = std::mem::replace(&mut self.loaded, new_loaded);
        self.last_seen = new_sig;

        if !old_handle.is_null() {
            // SAFETY: `old_handle` came from a successful `dlopen` and we
            // are about to drop our only reference to it.
            unsafe {
                dlclose(old_handle);
            }
        }
        // Best-effort cleanup of the previous on-disk copy.
        let _ = fs::remove_file(&old_loaded);

        Ok(())
    }
}

impl Drop for HotReload {
    fn drop(&mut self) {
        #[cfg(target_os = "macos")]
        unsafe {
            if !self.handle.is_null() {
                dlclose(self.handle);
                self.handle = ptr::null_mut();
            }
        }
        let _ = fs::remove_file(&self.loaded);
    }
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

/// Returns (mtime_nanos_since_epoch, file_len). Used as a cheap change-detector.
fn stat_signature(path: &Path) -> Result<(u128, u64), Error> {
    let md = fs::metadata(path)?;
    let mtime_nanos = md
        .modified()?
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        // If the system clock is before the epoch, fall back to 0 — we still
        // get change detection via the file length.
        .unwrap_or(0);
    Ok((mtime_nanos, md.len()))
}

/// `dlopen(path, RTLD_NOW | RTLD_LOCAL)` with proper error reporting.
#[cfg(target_os = "macos")]
unsafe fn dlopen_path(path: &Path) -> Result<*mut c_void, Error> {
    let c_path = path_to_cstring(path)?;
    // Clear any stale error first.
    let _ = unsafe { dlerror() };
    let h = unsafe { dlopen(c_path.as_ptr(), RTLD_NOW | RTLD_LOCAL) };
    if h.is_null() {
        return Err(Error::Dlopen(unsafe { take_dlerror() }));
    }
    Ok(h)
}

fn path_to_cstring(path: &Path) -> Result<CString, Error> {
    // On macOS paths are arbitrary bytes (NFD-normalized UTF-8 in practice),
    // but `Path` -> `&str` may fail for non-UTF-8 paths. Go via `OsStr`'s
    // byte view through `to_string_lossy` is wrong (it would mangle bytes),
    // so use the unix-only `OsStrExt::as_bytes`.
    use std::os::unix::ffi::OsStrExt;
    CString::new(path.as_os_str().as_bytes()).map_err(|_| Error::BadSourcePath)
}

/// Read and clear the current `dlerror()` message as a `String`.
///
/// # Safety
///
/// Must be called from the same thread that produced the error, and only
/// once per error (dlerror() consumes the message).
#[cfg(target_os = "macos")]
unsafe fn take_dlerror() -> String {
    let p = unsafe { dlerror() };
    if p.is_null() {
        return String::new();
    }
    // SAFETY: `dlerror` returns a pointer to a NUL-terminated C string owned
    // by libdyld; we copy out of it before returning.
    let cstr = unsafe { std::ffi::CStr::from_ptr(p) };
    cstr.to_string_lossy().into_owned()
}

/// Copy `source` to a sibling path with a random hex suffix inserted before
/// the `.dylib` extension. Returns the new path.
///
/// For example, `libfoo.dylib` -> `libfoo.a3f2b9c1d4e57f08.dylib`.
fn copy_with_random_suffix(source: &Path) -> Result<PathBuf, Error> {
    let parent = source.parent().unwrap_or_else(|| Path::new("."));
    let stem = source
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "plugin".to_string());
    let ext = source
        .extension()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "dylib".to_string());

    // Retry a few times in the astronomically-unlikely case of a collision.
    for _ in 0..8 {
        let hex = random_hex16();
        let name = format!("{stem}.{hex}.{ext}");
        let dest = parent.join(name);
        if !dest.exists() {
            fs::copy(source, &dest)?;
            return Ok(dest);
        }
    }
    // 8 collisions in a row means something is very wrong. Surface it.
    Err(Error::Io(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not find a free random suffix for the dylib copy",
    )))
}

// ---------------------------------------------------------------------------
// Tiny PRNG for the random suffix. Not cryptographic; just needs to avoid
// collisions across rapid reloads from the same process.
// ---------------------------------------------------------------------------

static PRNG_STATE: AtomicU64 = AtomicU64::new(0);

fn random_hex16() -> String {
    let v = next_u64();
    // 16 lowercase hex chars.
    format!("{v:016x}")
}

fn next_u64() -> u64 {
    // Lazy-init the PRNG on first use, mixing in the current time and the
    // address of a stack variable for a bit of per-process entropy.
    let mut state = PRNG_STATE.load(Ordering::Relaxed);
    if state == 0 {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9E3779B97F4A7C15);
        let stack_marker = 0u8;
        let addr = (&stack_marker as *const u8) as u64;
        let mut seed = now ^ addr.rotate_left(17) ^ 0xA5A5_A5A5_5A5A_5A5A;
        if seed == 0 {
            seed = 0xDEAD_BEEF_CAFE_F00D;
        }
        // Try to install our seed. If somebody beat us to it, use theirs.
        match PRNG_STATE.compare_exchange(0, seed, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => state = seed,
            Err(other) => state = other,
        }
    }

    // xorshift64
    let mut x = state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    PRNG_STATE.store(x, Ordering::Relaxed);
    x
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_hex_is_16_chars_and_varies() {
        let a = random_hex16();
        let b = random_hex16();
        assert_eq!(a.len(), 16);
        assert_eq!(b.len(), 16);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b, "two consecutive draws should differ with overwhelming probability");
    }

    #[test]
    fn copy_with_random_suffix_creates_distinct_files() {
        // Use a tempdir-free approach: write under std::env::temp_dir().
        let dir = std::env::temp_dir().join(format!("toasty_cake_reload_test_{}", random_hex16()));
        fs::create_dir_all(&dir).unwrap();
        let src = dir.join("libdummy.dylib");
        fs::write(&src, b"not really a dylib").unwrap();

        let a = copy_with_random_suffix(&src).unwrap();
        let b = copy_with_random_suffix(&src).unwrap();
        assert_ne!(a, b);
        assert!(a.exists());
        assert!(b.exists());
        assert_eq!(fs::read(&a).unwrap(), b"not really a dylib");

        // cleanup
        let _ = fs::remove_file(&a);
        let _ = fs::remove_file(&b);
        let _ = fs::remove_file(&src);
        let _ = fs::remove_dir(&dir);
    }

    #[test]
    fn stat_signature_changes_when_file_changes() {
        let dir = std::env::temp_dir().join(format!("toasty_cake_reload_test_{}", random_hex16()));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("f.bin");
        fs::write(&p, b"v1").unwrap();
        let s1 = stat_signature(&p).unwrap();
        // Sleep enough that mtime resolution definitely ticks (HFS+/APFS is ns).
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(&p, b"v2-with-different-length").unwrap();
        let s2 = stat_signature(&p).unwrap();
        assert_ne!(s1, s2);

        let _ = fs::remove_file(&p);
        let _ = fs::remove_dir(&dir);
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn non_macos_returns_not_macos_error() {
        let err = HotReload::new("whatever.dylib").unwrap_err();
        assert!(matches!(err, Error::NotMacOs));
    }
}
