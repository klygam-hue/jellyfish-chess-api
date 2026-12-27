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
    time::Instant,
};

use libloading::Library;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use shakmaty::Position;

use crate::{
    memory::PositionMemory,
    model::{self, Weights},
    position::{Game, legal_uci},
};

pub const MAX_DEPTH: i32 = 380;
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

type WeightedCreate = unsafe extern "C" fn(c_int, *const c_int, usize) -> *mut c_void;
type WeightedEvaluate = unsafe extern "C" fn(*const c_char, *const c_int, usize) -> c_int;
type EvalFeatures = unsafe extern "C" fn(*const c_char, *mut c_int, usize) -> c_int;

pub struct Engine {
    create: unsafe extern "C" fn(c_int) -> *mut c_void,
    weighted_create: Option<WeightedCreate>,
    weighted_evaluate: Option<WeightedEvaluate>,
    features: Option<EvalFeatures>,
    weights: Weights,
    destroy: unsafe extern "C" fn(*mut c_void),
    evaluate: unsafe extern "C" fn(*const c_char) -> c_int,
    search: SearchFn,
    parallel_search: Option<ParallelSearchFn>,
    threads: usize,
    max_threads: usize,
    clear: unsafe extern "C" fn(*mut c_void),
    handles: Mutex<Vec<CachedHandle>>,
    pub memory: Option<PositionMemory>,
    _library: Library,
}

#[derive(Deserialize)]
struct Manifest {
    abi: u32,
    binary: String,
    binary_sha256: String,
}

#[derive(Clone, serde::Serialize, Deserialize)]
pub struct Search {
    pub score: i32,
    pub depth: u32,
    pub nodes: u64,
    pub elapsed_ms: f64,
    pub stopped: bool,
    #[serde(default)]
    pub cached: bool,
    pub variation: Vec<String>,
}

#[derive(Clone, Copy)]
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
        let weights = model::load(&model::path(&directory))?;
        Self::load_profile(&directory, None, weights, false)
    }

    pub fn for_training(
        directory: &Path,
        weights: Weights,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        Self::load_profile(directory, None, weights, true)
    }

    #[cfg(test)]
    fn load_with_memory(
        directory: &Path,
        memory_path: Option<&Path>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        Self::load_profile(directory, memory_path, model::DEFAULT, false)
    }

    fn load_profile(
        directory: &Path,
        memory_path: Option<&Path>,
        weights: Weights,
        training: bool,
    ) -> Result<Self, Box<dyn std::error::Error>> {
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
            let network = include_bytes!("../../native/vendor/akimbo-v1.bin");
            let install = library
                .get::<unsafe extern "C" fn(*const u8, usize) -> c_int>(b"sc_install_network\0")?;
            if install(network.as_ptr(), network.len()) != 1 {
                return Err("failed to load evaluation network".into());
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
            let weighted_create = library
                .get::<WeightedCreate>(b"sc_create_weighted\0")
                .ok()
                .map(|symbol| *symbol);
            let weighted_evaluate = library
                .get::<WeightedEvaluate>(b"sc_evaluate_weighted\0")
                .ok()
                .map(|symbol| *symbol);
            let features = library
                .get::<EvalFeatures>(b"sc_eval_features\0")
                .ok()
                .map(|symbol| *symbol);
            if (training || weights != model::DEFAULT)
                && (weighted_create.is_none() || weighted_evaluate.is_none() || features.is_none())
            {
                return Err("run build-native to enable evaluation profiles and training".into());
            }
            let network_hash = format!("{:x}", Sha256::digest(network));
            let memory_version = if weights == model::DEFAULT {
                format!("{}:{network_hash}", manifest.binary_sha256)
            } else {
                format!("{}:{network_hash}:{weights:?}", manifest.binary_sha256)
            };
            Ok(Self {
                create: *library.get(b"sc_create\0")?,
                weighted_create,
                weighted_evaluate,
                features,
                weights,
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
                memory: if training {
                    None
                } else {
                    PositionMemory::open(&directory, &memory_version, memory_path)
                },
                _library: library,
            })
        }
    }

    pub fn evaluate(&self, fen: &str) -> Option<i32> {
        let fields: Vec<_> = fen.split_whitespace().collect();
        let key = self
            .memory
            .as_ref()
            .filter(|_| {
                fields.len() == 6
                    && fields[4].parse::<u32>().is_ok()
                    && fields[5].parse::<u32>().is_ok_and(|value| value > 0)
            })
            .map(|memory| memory.key("evaluation", &[fields[..4].join(" ").as_bytes()]));
        if let (Some(memory), Some(key)) = (&self.memory, &key)
            && let Some(score) = memory.recall::<i32>(key, 0.0, 0.0)
            && (-29_000..29_000).contains(&score)
        {
            return Some(score);
        }
        let fen = CString::new(fen).ok()?;
        let value = unsafe {
            match self
                .weighted_evaluate
                .filter(|_| self.weights != model::DEFAULT)
            {
                Some(evaluate) => evaluate(fen.as_ptr(), self.weights.as_ptr(), self.weights.len()),
                None => (self.evaluate)(fen.as_ptr()),
            }
        };
        let score = (-29_000..29_000).contains(&value).then_some(value)?;
        if let (Some(memory), Some(key)) = (&self.memory, &key) {
            memory.remember(key, &score, true, 0.0, 0.0, 0);
        }
        Some(score)
    }

    pub fn evaluation_features(&self, fen: &str) -> Option<(i32, Weights)> {
        let fen = CString::new(fen).ok()?;
        let mut features = [0; model::COUNT];
        let score =
            unsafe { (self.features?)(fen.as_ptr(), features.as_mut_ptr(), features.len()) };
        (-29_000..29_000)
            .contains(&score)
            .then_some((score, features))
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

    pub fn run_cached(
        &self,
        game: &Game,
        hints: &str,
        limits: Limits<'_>,
        control: Option<Control>,
    ) -> Option<Search> {
        let started = Instant::now();
        let cancel = control.as_ref().map(|control| control.stop.clone());
        let stopped = || {
            cancel
                .as_ref()
                .is_some_and(|stop| stop.load(Ordering::Relaxed))
        };
        let key = self
            .memory
            .as_ref()
            .filter(|_| limits.nodes == 0 && !stopped())
            .map(|memory| memory.search_key("search", game, hints, limits));
        if let (Some(memory), Some(key)) = (&self.memory, &key)
            && let Some(mut result) = memory.recall::<Search>(key, limits.cap, limits.soft)
            && result.valid(game, limits)
            && !stopped()
        {
            result.mark_cached();
            result.elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
            if let Some(callback) = control
                .as_ref()
                .and_then(|control| control.progress.as_ref())
            {
                let _ = panic::catch_unwind(AssertUnwindSafe(|| callback(result.clone())));
            }
            return Some(result);
        }
        let result = self.run(&game.root_fen, &game.history, hints, limits, control)?;
        if let (Some(memory), Some(key)) = (&self.memory, &key)
            && result.valid(game, limits)
            && !stopped()
        {
            memory.remember(
                key,
                &result,
                result.complete(limits.depth),
                limits.cap,
                limits.soft,
                result.depth,
            );
        }
        Some(result)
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
                raw: NonNull::new(unsafe {
                    match self
                        .weighted_create
                        .filter(|_| self.weights != model::DEFAULT)
                    {
                        Some(create) => {
                            create(limits.hash_mb, self.weights.as_ptr(), self.weights.len())
                        }
                        None => (self.create)(limits.hash_mb),
                    }
                })?,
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
    pub fn complete(&self, depth: i32) -> bool {
        let depth = if depth == 0 { MAX_DEPTH } else { depth } as u32;
        self.depth >= depth
            || (self.score.abs() >= 29_000 && (30_000 - self.score.abs()) as u32 <= self.depth)
    }

    pub fn valid(&self, game: &Game, limits: Limits<'_>) -> bool {
        let maximum = if limits.depth == 0 {
            MAX_DEPTH
        } else {
            limits.depth
        } as u32;
        let Some(first) = self.variation.first() else {
            return false;
        };
        if self.depth == 0
            || self.depth > maximum
            || !(-30_000..=30_000).contains(&self.score)
            || self.variation.len() > MAX_DEPTH as usize + 32
            || !self.elapsed_ms.is_finite()
            || self.elapsed_ms < 0.0
            || (!limits.roots.is_empty()
                && !limits.roots.split_whitespace().any(|root| root == first))
        {
            return false;
        }
        let mut board = game.board.clone();
        for text in &self.variation {
            let Some(mv) = legal_uci(&board, text) else {
                return false;
            };
            board.play_unchecked(mv);
        }
        true
    }

    pub fn mark_cached(&mut self) {
        self.cached = true;
        self.nodes = 0;
        self.elapsed_ms = 0.0;
    }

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
            cached: false,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::position::{Game, fen, legal_uci, uci};
    use serde_json::json;
    use shakmaty::{Chess, EnPassantMode, Position};

    fn engine() -> Engine {
        let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("../native/build");
        Engine::load_with_memory(&directory, Some(Path::new(":memory:")))
            .expect("run build-native before cargo test")
    }

    fn game(value: serde_json::Value) -> Game {
        Game::from_json(value.as_object().unwrap()).unwrap()
    }

    fn limits(depth: i32) -> Limits<'static> {
        Limits {
            cap: 0.0,
            soft: 0.0,
            depth,
            nodes: 0,
            roots: "",
            hash_mb: 8,
            threads: 1,
        }
    }

    fn run(engine: &Engine, game: &Game, limits: Limits<'_>) -> Search {
        engine
            .run(&game.root_fen, &game.history, "", limits, None)
            .unwrap()
    }

    fn replay(board: &Chess, line: &[String]) -> Chess {
        let mut board = board.clone();
        for text in line {
            let mv = legal_uci(&board, text).expect("illegal principal variation");
            board.play_unchecked(mv);
        }
        board
    }

    fn perft(board: &Chess, depth: u32) -> i64 {
        if depth == 0 {
            return 1;
        }
        board
            .legal_moves()
            .iter()
            .map(|&mv| {
                let mut next = board.clone();
                next.play_unchecked(mv);
                perft(&next, depth - 1)
            })
            .sum()
    }

    #[test]
    fn native_move_generation_matches_standard_chess() {
        let engine = engine();
        let native_perft = unsafe {
            engine
                ._library
                .get::<unsafe extern "C" fn(*const c_char, i32) -> i64>(b"sc_perft\0")
                .unwrap()
        };
        let start = game(json!({}));
        let kiwi = game(
            json!({"fen":"r3k2r/p1ppqpb1/bn2pnp1/3PN3/1p2P3/2N2Q1p/PPPBBPPP/R3K2R w KQkq - 0 1"}),
        );
        for (position, expected) in [(start, 197281), (kiwi, 4085603)] {
            let input = CString::new(position.root_fen).unwrap();
            assert_eq!(unsafe { native_perft(input.as_ptr(), 4) }, expected);
        }
        for position in [
            "k3r3/8/8/3pP3/8/8/8/4K3 w - d6 0 1",
            "r3k2r/8/8/8/2b5/8/8/R3K2R w KQkq - 0 1",
            "7k/P7/8/8/8/8/8/7K w - - 0 1",
            "4k3/8/8/8/8/8/4r3/4K3 w - - 0 1",
        ] {
            let game = game(json!({"fen":position}));
            let input = CString::new(position).unwrap();
            assert_eq!(
                unsafe { native_perft(input.as_ptr(), 3) },
                perft(&game.board, 3)
            );
        }
        let legal = unsafe {
            engine
                ._library
                .get::<unsafe extern "C" fn(*const c_char, *mut c_char, usize) -> i32>(
                    b"sc_legal\0",
                )
                .unwrap()
        };
        let mut board = Chess::default();
        let mut state = 20261108_u64;
        for _ in 0..2000 {
            if board.is_game_over() {
                board = Chess::default();
            }
            let input = CString::new(fen(&board, EnPassantMode::Always)).unwrap();
            let mut output = [0u8; 8192];
            assert_eq!(
                unsafe { legal(input.as_ptr(), output.as_mut_ptr().cast(), output.len()) },
                0
            );
            let text = unsafe { CStr::from_ptr(output.as_ptr().cast()) }
                .to_str()
                .unwrap();
            let actual: std::collections::BTreeSet<_> =
                text.split_whitespace().map(str::to_owned).collect();
            let moves = board.legal_moves();
            assert_eq!(actual, moves.iter().map(|&mv| uci(mv)).collect());
            assert!(engine.evaluate(input.to_str().unwrap()).is_some());
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            board.play_unchecked(moves[(state >> 32) as usize % moves.len()]);
        }
    }

    #[test]
    fn native_tactics_limits_and_history() {
        let engine = engine();
        let mate = game(json!({"fen":"7k/5Q2/6K1/8/8/8/8/8 w - - 0 1"}));
        let result = run(&engine, &mate, limits(4));
        assert_eq!(result.score, 29999);
        assert!(replay(&mate.board, &result.variation).is_checkmate());
        let queen = game(json!({"fen":"4k3/8/8/8/8/8/4q3/4R1K1 w - - 0 1"}));
        assert_eq!(
            run(
                &engine,
                &queen,
                Limits {
                    roots: "g1h1",
                    ..limits(3)
                }
            )
            .variation[0],
            "g1h1"
        );
        assert_eq!(run(&engine, &queen, limits(4)).variation[0], "e1e2");
        let start = game(json!({}));
        let limited = run(
            &engine,
            &start,
            Limits {
                nodes: 200,
                threads: 4,
                ..limits(12)
            },
        );
        assert_eq!(limited.nodes, 200);
        assert!(limited.stopped);
        replay(&start.board, &limited.variation);
        let stopped = engine
            .run(
                &start.root_fen,
                "",
                "",
                limits(12),
                Some(Control {
                    stop: Arc::new(AtomicBool::new(true)),
                    progress: None,
                }),
            )
            .unwrap();
        assert!(stopped.stopped);
        assert_eq!(stopped.depth, 0);
        replay(&start.board, &stopped.variation);
        let timed = run(
            &engine,
            &start,
            Limits {
                cap: 0.04,
                ..limits(24)
            },
        );
        assert!(timed.elapsed_ms < 500.0);
        replay(&start.board, &timed.variation);
        engine.clear();
        let repeated = game(json!({"moves": (["g1f3", "g8f6", "f3g1", "f6g8"].repeat(4))}));
        let result = run(&engine, &repeated, limits(4));
        assert!(result.variation.is_empty());
        assert_eq!(result.score, 0);
        assert!(
            Game::from_json(
                json!({"fen":"8/8/8/8/8/8/8/8 w - - 0 1"})
                    .as_object()
                    .unwrap()
            )
            .is_err()
        );
    }

    #[test]
    fn review_returns_five_distinct_legal_lines_for_each_side() {
        let engine = engine();
        for game in [game(json!({})), game(json!({"moves":["e4"]}))] {
            let review = crate::review::review(&engine, &game, "", limits(4), None).unwrap();
            assert_eq!(review.target_depth, 4);
            assert_eq!(review.candidates.len(), 5);
            assert_eq!(review.replies.len(), 5);
            assert!(review.best.depth <= 4);
            let mut opponent = game.board.clone();
            let mv = legal_uci(&opponent, &review.best.variation[0]).unwrap();
            opponent.play_unchecked(mv);
            for (board, lines) in [
                (&game.board, &review.candidates),
                (&opponent, &review.replies),
            ] {
                let mut roots = std::collections::HashSet::new();
                for line in lines {
                    assert!(roots.insert(&line.variation[0]));
                    assert_eq!(line.depth, 4);
                    replay(board, &line.variation);
                }
            }
        }
    }

    #[test]
    fn persistent_position_memory_reuses_completed_reviews_safely() {
        let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("../native/build");
        let path =
            std::env::temp_dir().join(format!("jellyfish-memory-{}.sqlite3", uuid::Uuid::new_v4()));
        let game = game(json!({"moves":["e4","e5"]}));
        let load = || Engine::load_with_memory(&directory, Some(&path)).unwrap();
        let engine = load();
        let first = crate::review::review(&engine, &game, "", limits(4), None).unwrap();
        assert!(!first.best.cached && first.best.nodes > 0);
        assert_eq!(first.candidates.len(), 5);
        assert_eq!(first.replies.len(), 5);
        let second = crate::review::review(&engine, &game, "", limits(4), None).unwrap();
        assert!(second.best.cached && second.best.nodes == 0);
        assert!(
            second
                .candidates
                .iter()
                .chain(&second.replies)
                .all(|line| line.cached)
        );
        assert_eq!(first.best.variation, second.best.variation);
        drop(engine);
        let engine = load();
        let restored = crate::review::review(&engine, &game, "", limits(4), None).unwrap();
        assert!(restored.best.cached && restored.best.nodes == 0);
        assert_eq!(first.best.score, restored.best.score);
        let deeper = crate::review::review(&engine, &game, "", limits(5), None).unwrap();
        assert!(!deeper.best.cached && deeper.best.nodes > 0);
        assert_eq!(deeper.best.depth, 5);
        let restricted = Limits {
            roots: "g1f3",
            ..limits(3)
        };
        let result = engine.run_cached(&game, "", restricted, None).unwrap();
        assert_eq!(result.variation[0], "g1f3");
        assert!(!result.cached);
        assert!(
            engine
                .run_cached(&game, "", restricted, None)
                .unwrap()
                .cached
        );
        let exact = engine
            .run_cached(
                &game,
                "",
                Limits {
                    nodes: 200,
                    ..limits(8)
                },
                None,
            )
            .unwrap();
        assert_eq!(exact.nodes, 200);
        assert!(!exact.cached);
        let cancelled = engine
            .run_cached(
                &game,
                "",
                restricted,
                Some(Control {
                    stop: Arc::new(AtomicBool::new(true)),
                    progress: None,
                }),
            )
            .unwrap();
        assert!(!cancelled.cached && cancelled.stopped);
        drop(engine);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn incremental_network_matches_reference() {
        let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("../native/build");
        let engine = Engine::for_training(&directory, model::DEFAULT).unwrap();
        for (fen, expected) in [
            (
                "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1",
                105,
            ),
            (
                "rnbqkbnr/pppppppp/8/8/8/6P1/PPPPPP1P/RNBQKBNR b KQkq - 0 1",
                47,
            ),
            (
                "rnbqkbnr/pp1ppppp/8/2p5/8/6P1/PPPPPP1P/RNBQKBNR w KQkq - 0 2",
                52,
            ),
        ] {
            assert_eq!(engine.evaluate(fen), Some(expected));
            assert_eq!(engine.evaluation_features(fen).unwrap().0, expected);
        }
    }

    #[test]
    fn trained_profile_changes_native_evaluation_and_search() {
        let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("../native/build");
        let baseline = Engine::for_training(&directory, model::DEFAULT).unwrap();
        let game =
            game(json!({"fen":"rnbqkb1r/pppppppp/5n2/8/2B1P3/8/PPPP1PPP/RNBQK1NR w KQkq - 1 3"}));
        let (score, features) = baseline.evaluation_features(&game.root_fen).unwrap();
        assert_eq!(baseline.evaluate(&game.root_fen), Some(score));
        let mut weights = [0; model::COUNT];
        let (i, _) = features
            .iter()
            .enumerate()
            .max_by_key(|(_, value)| value.abs())
            .unwrap();
        weights[i] = 40;
        let candidate = Engine::for_training(&directory, weights).unwrap();
        let adjusted = candidate.evaluate(&game.root_fen).unwrap();
        assert_ne!(score, adjusted);
        assert!((f64::from(adjusted - score) - f64::from(features[i]) / 60.0).abs() <= 1.0);
        let stopped = candidate
            .run(
                &game.root_fen,
                "",
                "",
                limits(8),
                Some(Control {
                    stop: Arc::new(AtomicBool::new(true)),
                    progress: None,
                }),
            )
            .unwrap();
        assert_eq!((stopped.depth, stopped.score), (0, adjusted));
    }
}
