// SPDX-License-Identifier: GPL-3.0-or-later

use std::{
    cell::RefCell,
    ffi::{CStr, CString, c_char, c_int, c_void},
    fs,
    panic::{self, AssertUnwindSafe},
    path::{Component, Path},
    ptr::{self, NonNull},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use libloading::Library;
use serde::Deserialize;
use sha2::{Digest, Sha256};

pub const MAX_DEPTH: i32 = 190;
pub const MAX_THREADS: usize = 64;

type Stop = Option<extern "C" fn() -> c_int>;
type Info = Option<extern "C" fn(*const c_char)>;
type SearchFn = unsafe extern "C" fn(
    *mut c_void,
    *const c_char,
    *const c_char,
    *const c_char,
    *const c_char,
    f64,
    f64,
    c_int,
    u64,
    Stop,
    Info,
    c_int,
    *mut c_char,
    usize,
) -> c_int;
type ParallelSearchFn = unsafe extern "C" fn(
    *mut c_void,
    *const c_char,
    *const c_char,
    *const c_char,
    *const c_char,
    f64,
    f64,
    c_int,
    u64,
    Stop,
    Info,
    c_int,
    c_int,
    *mut c_char,
    usize,
) -> c_int;

pub struct Engine {
    create: unsafe extern "C" fn(c_int) -> *mut c_void,
    destroy: unsafe extern "C" fn(*mut c_void),
    evaluate: unsafe extern "C" fn(*const c_char) -> c_int,
    search: SearchFn,
    parallel_search: Option<ParallelSearchFn>,
    threads: usize,
    max_threads: usize,
    clear: unsafe extern "C" fn(*mut c_void),
    handles: Mutex<Vec<CachedHandle>>,
    _library: Library,
}

#[derive(Deserialize)]
struct Manifest {
    abi: u32,
    binary: String,
    binary_sha256: String,
}

pub struct Search {
    pub score: i32,
    pub depth: u32,
    pub nodes: u64,
    pub elapsed_ms: f64,
    pub stopped: bool,
    pub variation: Vec<String>,
}

pub struct Limits<'a> {
    pub cap: f64,
    pub soft: f64,
    pub depth: i32,
    pub nodes: u64,
    pub roots: &'a str,
    pub hash_mb: i32,
    pub threads: usize,
}

pub struct Control {
    pub stop: Arc<AtomicBool>,
    pub progress: Option<Box<dyn Fn(Search) + Send>>,
}

thread_local! { static CONTROL: RefCell<Option<Control>> = const { RefCell::new(None) }; }

extern "C" fn should_stop() -> c_int {
    i32::from(CONTROL.with_borrow(|control| {
        control
            .as_ref()
            .is_some_and(|control| control.stop.load(Ordering::Relaxed))
    }))
}

extern "C" fn notify(raw: *const c_char) {
    if raw.is_null() {
        return;
    }
    let _ = panic::catch_unwind(AssertUnwindSafe(|| {
        CONTROL.with_borrow(|control| {
            if let Some(callback) = control
                .as_ref()
                .and_then(|control| control.progress.as_ref())
                && let Ok(text) = unsafe { CStr::from_ptr(raw) }.to_str()
                && let Some(result) = Search::parse(text)
            {
                callback(result);
            }
        });
    }));
}

struct ResetControl;
impl Drop for ResetControl {
    fn drop(&mut self) {
        CONTROL.set(None);
    }
}

impl Engine {
    pub fn load(directory: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let directory = directory.canonicalize()?;
        let manifest: Manifest = serde_json::from_slice(&fs::read(directory.join("build.json"))?)?;
        let filename = Path::new(&manifest.binary);
        if manifest.abi != 1
            || !matches!(
                filename.components().collect::<Vec<_>>().as_slice(),
                [Component::Normal(_)]
            )
            || filename.extension().and_then(|ext| ext.to_str())
                != Some(std::env::consts::DLL_EXTENSION)
        {
            return Err("invalid native engine manifest".into());
        }
        let path = directory.join(filename).canonicalize()?;
        if path.parent() != Some(directory.as_path())
            || format!("{:x}", Sha256::digest(fs::read(&path)?)) != manifest.binary_sha256
        {
            return Err("native engine path or checksum does not match the manifest".into());
        }
        unsafe {
            #[cfg(windows)]
            let library: Library = libloading::os::windows::Library::load_with_flags(
                path,
                libloading::os::windows::LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR
                    | libloading::os::windows::LOAD_LIBRARY_SEARCH_SYSTEM32,
            )?
            .into();
            #[cfg(not(windows))]
            let library = Library::new(path)?;
            let abi = library.get::<unsafe extern "C" fn() -> c_int>(b"sc_abi_version\0")?;
            if abi() != 1 {
                return Err("unsupported native engine ABI".into());
            }
            let parallel_search = library
                .get::<ParallelSearchFn>(b"sc_search_parallel\0")
                .ok()
                .map(|symbol| *symbol);
            let available = std::thread::available_parallelism()
                .map_or(1, usize::from)
                .min(MAX_THREADS);
            let threads = std::env::var("JELLYFISH_SEARCH_THREADS")
                .ok()
                .and_then(|value| value.parse::<usize>().ok())
                .filter(|value| *value != 0)
                .unwrap_or_else(num_cpus::get_physical)
                .min(available);
            Ok(Self {
                create: *library.get(b"sc_create\0")?,
                destroy: *library.get(b"sc_destroy\0")?,
                evaluate: *library.get(b"sc_evaluate\0")?,
                search: *library.get(b"sc_search\0")?,
                parallel_search,
                threads: if parallel_search.is_some() {
                    threads
                } else {
                    1
                },
                max_threads: if parallel_search.is_some() {
                    available
                } else {
                    1
                },
                clear: *library.get(b"sc_clear\0")?,
                handles: Mutex::new(Vec::new()),
                _library: library,
            })
        }
    }

    pub fn evaluate(&self, fen: &str) -> Option<i32> {
        let fen = CString::new(fen).ok()?;
        let value = unsafe { (self.evaluate)(fen.as_ptr()) };
        (-29_000..29_000).contains(&value).then_some(value)
    }

    pub fn clear(&self) {
        for handle in self.handles.lock().unwrap().iter_mut() {
            unsafe { (self.clear)(handle.raw.as_ptr()) };
        }
    }

    pub fn threads(&self) -> usize {
        self.threads
    }

    pub fn max_threads(&self) -> usize {
        self.max_threads
    }

    pub fn workers(&self, depth: i32, cap: f64, nodes: u64) -> usize {
        if (depth == 0 || depth >= 6) && (cap == 0.0 || cap >= 0.12) && nodes == 0 {
            self.threads
        } else {
            1
        }
    }

    pub fn search(
        &self,
        fen: &str,
        moves: &str,
        hints: &str,
        cap: f64,
        soft: f64,
        depth: i32,
    ) -> Option<Search> {
        let threads = self.workers(depth, cap, 0);
        self.run(
            fen,
            moves,
            hints,
            Limits {
                cap,
                soft,
                depth,
                nodes: 0,
                roots: "",
                hash_mb: if threads > 1 { 64 } else { 16 },
                threads,
            },
            None,
        )
    }

    pub fn run(
        &self,
        fen: &str,
        moves: &str,
        hints: &str,
        limits: Limits<'_>,
        control: Option<Control>,
    ) -> Option<Search> {
        let fen = CString::new(fen).ok()?;
        let moves = CString::new(moves).ok()?;
        let hints = CString::new(hints).ok()?;
        let roots = CString::new(limits.roots).ok()?;
        let stop: Stop = control.as_ref().map(|_| should_stop as _);
        let info: Info = control
            .as_ref()
            .and_then(|item| item.progress.as_ref())
            .map(|_| notify as _);
        CONTROL.set(control);
        let _reset = ResetControl;
        let cached = {
            let mut handles = self.handles.lock().unwrap();
            handles
                .iter()
                .position(|handle| handle.hash_mb == limits.hash_mb)
                .map(|index| handles.swap_remove(index))
        };
        let item = match cached {
            Some(handle) => handle,
            None => CachedHandle {
                raw: NonNull::new(unsafe { (self.create)(limits.hash_mb) })?,
                hash_mb: limits.hash_mb,
            },
        };
        let handle = NativeHandle {
            engine: self,
            item: Some(item),
        };
        let mut output = [0u8; 8192];
        let raw = handle.item.as_ref()?.raw.as_ptr();
        let roots = if limits.roots.is_empty() {
            ptr::null()
        } else {
            roots.as_ptr()
        };
        let threads = limits.threads.min(self.max_threads);
        let status = unsafe {
            if let Some(search) = self.parallel_search.filter(|_| threads > 1) {
                search(
                    raw,
                    fen.as_ptr(),
                    moves.as_ptr(),
                    roots,
                    hints.as_ptr(),
                    limits.cap,
                    limits.soft,
                    limits.depth,
                    limits.nodes,
                    stop,
                    info,
                    1,
                    threads as c_int,
                    output.as_mut_ptr().cast(),
                    output.len(),
                )
            } else {
                (self.search)(
                    raw,
                    fen.as_ptr(),
                    moves.as_ptr(),
                    roots,
                    hints.as_ptr(),
                    limits.cap,
                    limits.soft,
                    limits.depth,
                    limits.nodes,
                    stop,
                    info,
                    1,
                    output.as_mut_ptr().cast(),
                    output.len(),
                )
            }
        };
        if status != 0 {
            return None;
        }
        let end = output.iter().position(|byte| *byte == 0)?;
        Search::parse(std::str::from_utf8(&output[..end]).ok()?)
    }
}

impl Search {
    fn parse(text: &str) -> Option<Search> {
        let mut fields = text.split_ascii_whitespace();
        let score = fields.next()?.parse::<i32>().ok()?;
        let depth = fields.next()?.parse::<u32>().ok()?;
        let nodes = fields.next()?.parse().ok()?;
        let seconds = fields.next()?.parse::<f64>().ok()?;
        let stopped = match fields.next()? {
            "0" => false,
            "1" => true,
            _ => return None,
        };
        if !(-30_000..=30_000).contains(&score)
            || depth > MAX_DEPTH as u32
            || !seconds.is_finite()
            || seconds < 0.0
        {
            return None;
        }
        Some(Search {
            score,
            depth,
            nodes,
            elapsed_ms: (seconds * 100_000.0).round() / 100.0,
            stopped,
            variation: fields.map(str::to_owned).collect(),
        })
    }
}

struct NativeHandle<'a> {
    engine: &'a Engine,
    item: Option<CachedHandle>,
}

struct CachedHandle {
    raw: NonNull<c_void>,
    hash_mb: i32,
}

unsafe impl Send for CachedHandle {}

impl Drop for NativeHandle<'_> {
    fn drop(&mut self) {
        if let Some(item) = self.item.take() {
            let mut handles = self.engine.handles.lock().unwrap();
            if handles.len() < 2 {
                handles.push(item);
            } else {
                unsafe { (self.engine.destroy)(item.raw.as_ptr()) }
            }
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        for item in self.handles.get_mut().unwrap().drain(..) {
            unsafe { (self.destroy)(item.raw.as_ptr()) };
        }
    }
}
