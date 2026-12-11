//! Compiler discovery and sandboxed, cached compilation.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, OnceLock, Weak};

use anyhow::{Context, Result};
use parking_lot::{Mutex, MutexGuard};
use serde::{Deserialize, Serialize};

use crate::workspace::{retry_io, Worker};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Lang {
    C,
    Cpp,
}

impl Lang {
    pub fn from_path(p: &Path) -> Option<Lang> {
        let ext = p.extension()?.to_str()?.to_ascii_lowercase();
        match ext.as_str() {
            "c" => Some(Lang::C),
            "cpp" | "cc" | "cxx" | "c++" => Some(Lang::Cpp),
            _ => None,
        }
    }
    pub const SOURCE_EXTS: [&'static str; 5] = ["cpp", "cc", "cxx", "c", "c++"];
}

/// One configured compiler.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CompilerConfig {
    pub lang: Lang,
    /// Full path to g++.exe / gcc.exe.
    pub path: PathBuf,
    /// Arguments placed before `-o <exe> <sources>`.
    pub args: String,
}

impl CompilerConfig {
    pub fn default_args(lang: Lang) -> &'static str {
        match lang {
            Lang::Cpp => "-O2 -std=c++17 -static -DONLINE_JUDGE",
            Lang::C => "-O2 -std=c11 -static -DONLINE_JUDGE -lm",
        }
    }
    pub fn bin_dir(&self) -> PathBuf {
        self.path.parent().map(Path::to_path_buf).unwrap_or_default()
    }
    /// Directory that must be readable inside the sandbox (the toolchain
    /// root, i.e. the parent of `bin`).
    pub fn toolchain_root(&self) -> PathBuf {
        let bin = self.bin_dir();
        match bin.file_name().and_then(|n| n.to_str()) {
            Some(n) if n.eq_ignore_ascii_case("bin") => bin.parent().map(Path::to_path_buf).unwrap_or(bin),
            _ => bin,
        }
    }
    /// First line of `--version`, used in cache keys and shown in the UI.
    pub fn version(&self) -> String {
        hidden(Command::new(&self.path))
            .arg("--version")
            .output()
            .ok()
            .and_then(|o| String::from_utf8_lossy(&o.stdout).lines().next().map(str::to_string))
            .unwrap_or_default()
    }
}

/// Find MinGW style compilers in the usual places.
pub fn detect_compilers() -> Vec<CompilerConfig> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(d) = exe.parent() {
            // Portable bundle: <app>/mingw64/bin
            dirs.push(d.join("mingw64").join("bin"));
            dirs.push(d.join("compiler").join("bin"));
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&path));
    }
    for d in [
        "C:\\mingw64\\bin",
        "C:\\msys64\\ucrt64\\bin",
        "C:\\msys64\\mingw64\\bin",
        "C:\\TDM-GCC-64\\bin",
        "C:\\Program Files\\Dev-Cpp\\MinGW64\\bin",
        "C:\\Program Files (x86)\\Dev-Cpp\\MinGW64\\bin",
        "C:\\MinGW\\bin",
        "C:\\winlibs\\mingw64\\bin",
    ] {
        dirs.push(PathBuf::from(d));
    }
    let mut out: Vec<CompilerConfig> = Vec::new();
    for d in dirs {
        for (lang, exe) in [(Lang::Cpp, "g++.exe"), (Lang::C, "gcc.exe")] {
            let p = d.join(exe);
            if p.is_file() && !out.iter().any(|c| c.lang == lang) {
                // Skip Git for Windows' MSYS shims etc.: they live in usr\bin
                if p.to_string_lossy().to_ascii_lowercase().contains("\\git\\") {
                    continue;
                }
                out.push(CompilerConfig { lang, path: p, args: CompilerConfig::default_args(lang).into() });
            }
        }
    }
    out
}

/// Runtime DLLs of MinGW-w64 GCC that programs built without `-static` (or
/// with `-fopenmp`, `__float128`, ...) load. The portable bundle must ship them.
pub const RUNTIME_DLLS: [&str; 6] = [
    "libstdc++-6.dll",
    "libgcc_s_seh-1.dll",
    "libwinpthread-1.dll",
    "libgomp-1.dll",
    "libquadmath-0.dll",
    "libatomic-1.dll",
];

/// `PATH` for running judged programs: the folders of `compilers` (where
/// MinGW keeps its runtime DLLs), then System32. Those folders are already
/// readable inside the sandbox (see `Toolchain::grant_read`).
pub fn runtime_path(compilers: &[CompilerConfig]) -> std::ffi::OsString {
    let mut dirs: Vec<PathBuf> = Vec::new();
    for c in compilers {
        let bin = c.bin_dir();
        if !bin.as_os_str().is_empty() && !dirs.contains(&bin) {
            dirs.push(bin);
        }
    }
    let sysroot = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    dirs.push(Path::new(&sysroot).join("System32"));
    std::env::join_paths(dirs).unwrap_or_default()
}

/// A command that never opens a console window (the GUI has no console).
fn hidden(mut c: Command) -> Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    c
}

/// Root of precompiled headers, readable by build sandboxes.
fn pch_root() -> PathBuf {
    crate::workspace::work_base()
        .parent()
        .map(|p| p.join("pch-sandboxed"))
        .unwrap_or_else(|| PathBuf::from("pch-sandboxed"))
}

/// Precompiled `<bits/stdc++.h>` for this compiler and its arguments: an
/// include directory containing `bits/stdc++.h.gch`, shared across builds.
/// The compiler flags can come from the contest, so this step uses the same
/// AppContainer as ordinary compilation.
fn ensure_pch(
    worker: &Worker,
    compiler: &CompilerConfig,
    version: &str,
    limits: &BuildLimits,
    root: &Path,
) -> Option<PathBuf> {
    static BUILT: LazyLock<Mutex<HashMap<PathBuf, bool>>> = LazyLock::new(Default::default);

    // Only flags that affect the preprocessor / code generation matter.
    let flags: Vec<String> = split_args(&compiler.args)
        .into_iter()
        .filter(|a| !a.starts_with("-l") && a != "-static" && a != "-s")
        .collect();
    let mut h = blake3::Hasher::new();
    h.update(compiler.path.to_string_lossy().as_bytes());
    h.update(version.as_bytes());
    h.update(flags.join("\0").as_bytes());
    let dir = root.join(&h.finalize().to_hex()[..20]);

    let mut built = BUILT.lock();
    if let Some(ok) = built.get(&dir) {
        return ok.then_some(dir);
    }
    if std::fs::create_dir_all(root).is_err() || sandbox::Toolchain::grant_read(root).is_err() {
        built.insert(dir, false);
        return None;
    }
    let gch = dir.join("bits").join("stdc++.h.gch");
    let result = if gch.is_file() {
        Some(dir.clone())
    } else {
        let make = || -> Option<PathBuf> {
            std::fs::create_dir_all(gch.parent()?).ok()?;
            let scratch = worker.fresh_build_dir().ok()?;
            let wrapper = scratch.join("wrapper.hpp");
            std::fs::write(&wrapper, "#include <bits/stdc++.h>\n").ok()?;
            let output = scratch.join("header.gch");
            let mut spec = compiler_spec(worker, compiler, &scratch, limits);
            spec.args = flags.iter().map(Into::into).collect();
            spec.args.extend(["-x".into(), "c++-header".into(), wrapper.into(), "-o".into(), output.clone().into()]);
            spec.limits.watch_files.push(output.clone());
            spec.limits.output_bytes = 512 << 20;
            worker.build_container().wipe_profile_temp();
            if worker.build_container().run(spec).ok()?.outcome != sandbox::Outcome::Ok
                || !sandbox::is_plain_dir(&scratch)
                || !sandbox::is_single_link_file(&output)
            {
                return None;
            }
            // Keep the shared header out of the build container's writable
            // tree, and publish only a complete file from this process.
            let mut tmp = tempfile::NamedTempFile::new_in(gch.parent()?).ok()?;
            std::io::copy(&mut std::fs::File::open(output).ok()?, tmp.as_file_mut()).ok()?;
            if tmp.persist_noclobber(&gch).is_err() && !gch.is_file() {
                return None;
            }
            Some(dir.clone())
        };
        let r = make();
        if r.is_none() {
            log::warn!("could not build precompiled header for {}", compiler.path.display());
        }
        r
    };
    built.insert(dir, result.is_some());
    result
}

/// Split an argument string, honouring double quotes.
pub fn split_args(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut any = false;
    for ch in s.chars() {
        match ch {
            '"' => {
                quoted = !quoted;
                any = true;
            }
            c if c.is_whitespace() && !quoted => {
                if any {
                    out.push(std::mem::take(&mut cur));
                    any = false;
                }
            }
            c => {
                cur.push(c);
                any = true;
            }
        }
    }
    if any {
        out.push(cur);
    }
    out
}

/// Inputs of one build.
#[derive(Debug, Clone)]
pub struct BuildRequest {
    /// (file on disk, name inside the build directory, pass on command line)
    pub files: Vec<(PathBuf, String, bool)>,
    pub compiler: CompilerConfig,
    pub extra_args: String,
}

#[derive(Debug, Clone)]
pub enum BuildOutput {
    /// `lease` keeps `exe` from being evicted from the cache while it is in
    /// use; `fresh` is true when it was compiled now (not a cache hit).
    Ok {
        exe: PathBuf,
        log: String,
        lease: Lease,
        fresh: bool,
    },
    Failed {
        log: String,
    },
}

#[derive(Debug, Default)]
struct LeaseTable {
    count: HashMap<PathBuf, usize>,
    /// Programs whose last lease ended, oldest first.
    released: VecDeque<PathBuf>,
    queued: HashSet<PathBuf>,
}

/// Shared by all builders and collectors for this cache directory.
#[derive(Debug, Default)]
pub(crate) struct CacheDirectory {
    leases: Mutex<LeaseTable>,
    reclaim: Mutex<Option<(u64, std::time::Instant)>>,
    writes: Mutex<()>,
    used: OnceLock<AtomicU64>,
    changes: AtomicU64,
    scans: AtomicU64,
    lease_wait_ns: AtomicU64,
    debug: bool,
}

impl CacheDirectory {
    pub(crate) fn open(dir: &Path) -> Result<Arc<Self>> {
        static CACHES: LazyLock<Mutex<HashMap<PathBuf, Weak<CacheDirectory>>>> = LazyLock::new(Default::default);
        {
            let dirs = CACHES.lock();
            if let Some(cache) = dirs.get(dir).and_then(Weak::upgrade) {
                return Ok(cache);
            }
        }
        std::fs::create_dir_all(dir)?;
        let key = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
        let mut dirs = CACHES.lock();
        if let Some(cache) = dirs.get(&key).and_then(Weak::upgrade) {
            dirs.insert(dir.to_path_buf(), Arc::downgrade(&cache));
            return Ok(cache);
        }
        dirs.retain(|_, cache| cache.strong_count() > 0);
        let cache = Arc::new(Self { debug: std::env::var_os("OIJ_DEBUG").is_some(), ..Self::default() });
        dirs.insert(key, Arc::downgrade(&cache));
        dirs.insert(dir.to_path_buf(), Arc::downgrade(&cache));
        Ok(cache)
    }

    fn lock_leases(&self) -> MutexGuard<'_, LeaseTable> {
        let start = self.debug.then(std::time::Instant::now);
        let guard = self.leases.lock();
        if let Some(start) = start {
            self.lease_wait_ns.fetch_add(start.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
        guard
    }

    pub(crate) fn track_usage(&self, dir: &Path) {
        if self.used.get().is_some() {
            return;
        }
        // Keep publications out of the initial measurement without holding the lease lock.
        let _writes = self.writes.lock();
        self.used.get_or_init(|| {
            self.scans.fetch_add(1, Ordering::Relaxed);
            AtomicU64::new(
                cache_files(dir)
                    .filter(|e| !e.path().extension().is_some_and(|x| x == "tmp"))
                    .filter_map(|e| e.metadata().ok().filter(|m| m.is_file()))
                    .map(|m| m.len())
                    .sum(),
            )
        });
    }

    fn record_write(&self, old_size: u64, new_size: u64) {
        if self.used.get().is_some() {
            self.adjust_usage(old_size, new_size);
            self.changes.fetch_add(1, Ordering::Release);
        }
    }

    fn adjust_usage(&self, old_size: u64, new_size: u64) {
        if let Some(used) = self.used.get() {
            if new_size >= old_size {
                used.fetch_add(new_size - old_size, Ordering::Relaxed);
            } else {
                let _ = used.try_update(Ordering::Relaxed, Ordering::Relaxed, |bytes| {
                    Some(bytes.saturating_sub(old_size - new_size))
                });
            }
        }
    }

    pub(crate) fn make_room(&self, dir: &Path, limit: u64, target: u64) -> bool {
        let Some(used) = self.used.get() else { return true };
        if used.load(Ordering::Relaxed) <= limit {
            return true;
        }
        let mut blocked_at = self.reclaim.lock();
        let bytes = used.load(Ordering::Relaxed);
        if bytes <= limit {
            return true;
        }
        let generation = self.changes.load(Ordering::Acquire);
        if blocked_at.is_some_and(|(seen, at)| seen == generation && at.elapsed().as_secs() < 1) {
            return false;
        }
        self.evict(dir, bytes.saturating_sub(target));
        let room = used.load(Ordering::Relaxed) <= limit;
        // Retry if a program became available (or was published) during collection.
        *blocked_at = (!room).then(|| (generation, std::time::Instant::now()));
        room
    }

    fn evict(&self, dir: &Path, need: u64) {
        let mut released = {
            let mut leases = self.lock_leases();
            leases.queued.clear();
            std::mem::take(&mut leases.released)
        };
        let mut freed = 0;
        while freed < need {
            let Some(name) = released.pop_front() else { break };
            freed += self.remove_unleased(dir, &name);
        }
        if !released.is_empty() {
            let mut leases = self.lock_leases();
            // Keep the older entries first, but leave any re-released path
            // at its newer position.
            released.retain(|name| leases.queued.insert(name.clone()));
            released.append(&mut leases.released);
            leases.released = released;
        }
        if freed >= need {
            return;
        }

        // Enumerating and sorting candidates does not block cache hits or lease drops.
        self.scans.fetch_add(1, Ordering::Relaxed);
        let mut old: Vec<_> = cache_files(dir)
            .filter(|e| e.path().extension().is_some_and(|x| x.eq_ignore_ascii_case("exe")))
            .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, PathBuf::from(e.file_name()))))
            .collect();
        old.sort_unstable();
        for (_, name) in old {
            freed += self.remove_unleased(dir, &name);
            if freed >= need {
                break;
            }
        }
    }

    fn remove_unleased(&self, dir: &Path, name: &Path) -> u64 {
        let path = dir.join(name);
        let leases = self.lock_leases();
        if leases.count.contains_key(name) {
            return 0;
        }
        let Ok(meta) = std::fs::metadata(&path) else { return 0 };
        if std::fs::remove_file(&path).is_err() {
            return 0;
        }
        let log = path.with_extension("log");
        let mut freed = meta.len();
        if let Ok(meta) = std::fs::metadata(&log) {
            if std::fs::remove_file(&log).is_ok() {
                freed += meta.len();
            }
        }
        self.adjust_usage(freed, 0);
        freed
    }

    pub(crate) fn debug_stats(&self) -> (u64, u64) {
        (self.scans.load(Ordering::Relaxed), self.lease_wait_ns.load(Ordering::Relaxed))
    }
}

/// Keeps a cached program from being evicted while it is alive.
#[derive(Debug)]
pub struct Lease {
    cache: Arc<CacheDirectory>,
    name: PathBuf,
}

impl Lease {
    fn acquire(cache: &Arc<CacheDirectory>, table: &mut LeaseTable, name: &Path) -> Lease {
        *table.count.entry(name.to_path_buf()).or_default() += 1;
        Lease { cache: cache.clone(), name: name.to_path_buf() }
    }
}

impl Clone for Lease {
    fn clone(&self) -> Lease {
        Lease::acquire(&self.cache, &mut self.cache.lock_leases(), &self.name)
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut table = self.cache.lock_leases();
        let count = table.count.get_mut(&self.name).expect("live lease");
        *count -= 1;
        if *count == 0 {
            table.count.remove(&self.name);
            if self.cache.used.get().is_some() {
                if table.queued.insert(self.name.clone()) {
                    table.released.push_back(self.name.clone());
                }
                self.cache.changes.fetch_add(1, Ordering::Release);
            }
        }
    }
}

/// Files read once, used both to derive the cache key and to stage the build.
pub(crate) struct BuildInputs {
    files: Vec<Vec<u8>>,
}

impl BuildInputs {
    pub(crate) fn source_hash(&self, req: &BuildRequest, count: usize) -> String {
        let mut h = blake3::Hasher::new();
        for ((path, _, _), bytes) in req.files.iter().zip(&self.files).take(count) {
            hash_source(&mut h, path, bytes);
        }
        h.finalize().to_hex()[..32].to_string()
    }
}

pub(crate) fn hash_source(h: &mut blake3::Hasher, path: &Path, bytes: &[u8]) {
    h.update(path.file_name().unwrap_or_default().to_string_lossy().as_bytes());
    h.update(&(bytes.len() as u64).to_le_bytes());
    h.update(bytes);
}

impl BuildRequest {
    pub(crate) fn read_inputs(&self) -> Result<BuildInputs> {
        self.read_inputs_with_first(None)
    }

    pub(crate) fn read_inputs_with_first(&self, mut first: Option<Vec<u8>>) -> Result<BuildInputs> {
        let files = self
            .files
            .iter()
            .map(|(path, _, _)| {
                if let Some(bytes) = first.take() {
                    return Ok(bytes);
                }
                std::fs::read(path).with_context(|| format!("reading {}", path.display()))
            })
            .collect::<Result<_>>()?;
        Ok(BuildInputs { files })
    }

    pub fn cache_key(&self, compiler_version: &str) -> Result<String> {
        Ok(self.key(compiler_version, &self.read_inputs()?))
    }

    fn key(&self, compiler_version: &str, inputs: &BuildInputs) -> String {
        let mut h = blake3::Hasher::new();
        h.update(self.compiler.path.to_string_lossy().as_bytes());
        h.update(b"\0");
        h.update(compiler_version.as_bytes());
        h.update(b"\0");
        h.update(self.compiler.args.as_bytes());
        h.update(b"\0");
        h.update(self.extra_args.as_bytes());
        h.update(b"\0strip");
        for ((_, name, main), data) in self.files.iter().zip(&inputs.files) {
            h.update(b"\0file\0");
            h.update(name.as_bytes());
            h.update(&[*main as u8]);
            h.update(&(data.len() as u64).to_le_bytes());
            h.update(data);
        }
        h.finalize().to_hex()[..32].to_string()
    }
}

const LOG_LIMIT: usize = 16 * 1024;

fn compiler_spec(worker: &Worker, compiler: &CompilerConfig, dir: &Path, limits: &BuildLimits) -> sandbox::RunSpec {
    let mut l = sandbox::Limits::program(limits.cpu_ms, limits.memory_mb << 20);
    l.wall_ms = limits.cpu_ms * 2 + 5000;
    l.memory_per_job = true;
    l.max_processes = 16;
    l.affinity = worker.affinity();
    let sysroot = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
    sandbox::RunSpec::new(&compiler.path, dir, l)
        .env("PATH", format!("{};{sysroot}\\System32", compiler.bin_dir().display()))
}

/// Linker output name. Not `.exe`: antivirus software scans a newly written
/// executable when it is closed and blocks every access (our move into the
/// cache) until the scan ends — 0.4 s on average and up to several seconds
/// with many compilers at once, idling the compile thread. A `.bin` file is
/// left alone until it is first run, and then scanned once (instead of twice:
/// on close and again on first run).
const OUT_NAME: &str = "__oij_out.bin";

fn read_log(path: &Path) -> String {
    if !sandbox::is_single_link_file(path) {
        return String::new();
    }
    let mut data = Vec::new();
    if let Ok(file) = std::fs::File::open(path) {
        let _ = file.take((LOG_LIMIT + 1) as u64).read_to_end(&mut data);
    }
    let mut s = String::from_utf8_lossy(&data[..data.len().min(LOG_LIMIT)]).into_owned();
    if data.len() > LOG_LIMIT {
        s.push_str("\n… (truncated)");
    }
    s
}

/// Exclusive right to build one cache key; released (waking waiters) on drop.
struct Claim(String);

type InFlight = (std::sync::Mutex<std::collections::HashSet<String>>, std::sync::Condvar);

fn in_flight() -> &'static InFlight {
    static S: std::sync::OnceLock<InFlight> = std::sync::OnceLock::new();
    S.get_or_init(Default::default)
}

impl Claim {
    /// `Some` if the caller should build `key`; `None` after waiting for
    /// another builder of the same key to finish (check the cache again).
    fn take(key: &str) -> Option<Claim> {
        let (m, cv) = in_flight();
        let mut set = m.lock().unwrap_or_else(|e| e.into_inner());
        if set.insert(key.to_string()) {
            return Some(Claim(key.to_string()));
        }
        while set.contains(key) {
            set = cv.wait(set).unwrap_or_else(|e| e.into_inner());
        }
        None
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        let (m, cv) = in_flight();
        m.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.0);
        cv.notify_all();
    }
}

/// Settings for compilation in the sandbox.
#[derive(Debug, Clone)]
pub struct BuildLimits {
    pub cpu_ms: u64,
    pub memory_mb: u64,
}

impl Default for BuildLimits {
    fn default() -> Self {
        BuildLimits { cpu_ms: 20_000, memory_mb: 2048 }
    }
}

/// Compile in the worker's sandbox, using `cache_dir` to skip work.
/// Compilation errors are cached too, so re-judging never recompiles.
pub fn build(
    worker: &Worker,
    req: &BuildRequest,
    compiler_version: &str,
    cache_dir: &Path,
    limits: &BuildLimits,
) -> Result<BuildOutput> {
    let inputs = req.read_inputs()?;
    build_with_inputs(worker, req, &inputs, compiler_version, cache_dir, limits)
}

pub(crate) fn build_with_inputs(
    worker: &Worker,
    req: &BuildRequest,
    inputs: &BuildInputs,
    compiler_version: &str,
    cache_dir: &Path,
    limits: &BuildLimits,
) -> Result<BuildOutput> {
    let t_enter = std::time::Instant::now();
    let cache = CacheDirectory::open(cache_dir)?;
    let key = req.key(compiler_version, inputs);
    let exe_name = PathBuf::from(format!("{key}.exe"));
    let cached_exe = cache_dir.join(&exe_name);
    let cached_log = cache_dir.join(format!("{key}.log"));
    let cached_fail = cache_dir.join(format!("{key}.fail"));
    // Several workers (the compile pipeline and the judging workers) may
    // ask for the same build; only one compiles, the others wait for it.
    let lookup = || {
        let mut leases = cache.lock_leases();
        if cached_exe.is_file() {
            let lease = Lease::acquire(&cache, &mut leases, &exe_name);
            drop(leases);
            Some(BuildOutput::Ok { exe: cached_exe.clone(), log: read_log(&cached_log), lease, fresh: false })
        } else if cached_fail.is_file() {
            Some(BuildOutput::Failed { log: read_log(&cached_fail) })
        } else {
            None
        }
    };
    let _claim = loop {
        if let Some(hit) = lookup() {
            return Ok(hit);
        }
        if let Some(c) = Claim::take(&key) {
            // The previous claim may have finished between lookup and take.
            if let Some(hit) = lookup() {
                return Ok(hit);
            }
            break c;
        }
    };

    let mut args: Vec<String> = Vec::new();
    if req.compiler.lang == Lang::Cpp
        && req
            .files
            .iter()
            .zip(&inputs.files)
            .any(|((_, _, main), data)| *main && data.windows(14).any(|w| w == b"bits/stdc++.h>"))
    {
        if let Some(pch) = ensure_pch(worker, &req.compiler, compiler_version, limits, &pch_root()) {
            // GCC finds bits/stdc++.h.gch here first; with mismatching flags
            // it silently falls back to the real header.
            args.push(format!("-I{}", pch.display()));
        }
    }
    args.extend(split_args(&req.compiler.args));
    args.extend(split_args(&req.extra_args));
    // Drop symbol tables: cached programs get ~60% smaller (a statically
    // linked program is 0.5-2.5 MB otherwise); running them is unaffected.
    args.push("-s".into());
    args.push("-o".into());
    args.push(OUT_NAME.into());
    let dir = worker.fresh_build_dir()?;
    for ((_, name, main), data) in req.files.iter().zip(&inputs.files) {
        anyhow::ensure!(crate::model::valid_relative_file(name), "invalid staged source path {name:?}");
        let dst = dir.join(name);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        retry_io(|| std::fs::write(&dst, data)).with_context(|| format!("writing {}", dst.display()))?;
        if *main {
            args.push(format!("./{name}"));
        }
    }
    // Libraries must come after sources for GNU ld.
    let (libs, rest): (Vec<String>, Vec<String>) = args.into_iter().partition(|a| a.starts_with("-l"));
    let mut args = rest;
    args.extend(libs);

    let log_path = dir.join("__oij_compile.log");
    let log = std::fs::File::create(&log_path)?;
    let log2 = log.try_clone()?;
    let mut spec = compiler_spec(worker, &req.compiler, &dir, limits);
    spec.limits.output_bytes = 4 << 20;
    spec.limits.watch_files.push(log_path.clone());
    spec.args = args.into_iter().map(Into::into).collect();
    spec.stdout = sandbox::Stdio::File(log);
    spec.stderr = sandbox::Stdio::File(log2);
    // GCC keeps intermediate files in TEMP, which CreateProcess points at the
    // build container's profile folder; start from an empty one every time.
    worker.build_container().wipe_profile_temp();
    let prep_ms = t_enter.elapsed().as_millis();
    let t0 = std::time::Instant::now();
    let r = worker.build_container().run(spec).context("starting compiler")?;
    if std::env::var_os("OIJ_DEBUG").is_some() {
        eprintln!(
            "[w{}] compile {:?}: {:?} in {} ms (cpu {} ms) prep {} ms",
            worker.index(),
            req.files[0].1,
            r.outcome,
            t0.elapsed().as_millis(),
            r.cpu_ms,
            prep_ms
        );
    }

    anyhow::ensure!(sandbox::is_plain_dir(&dir), "compiler scratch directory changed unexpectedly");
    let mut text = read_log(&log_path);
    let out_exe = dir.join(OUT_NAME);
    if r.outcome == sandbox::Outcome::Ok && sandbox::is_single_link_file(&out_exe) {
        // Move, not copy: a copy is a new file that antivirus software scans
        // again; a moved file keeps its scan result.
        let tmp = cache_dir.join(format!("{key}.{}.tmp", worker.index()));
        if retry_io(|| std::fs::rename(&out_exe, &tmp)).is_ok() {
            // Drop the build sandbox's access inherited from the build folder.
            sandbox::reset_acl(&tmp).context("resetting permissions of compiled program")?;
        } else {
            // Different volume.
            retry_io(|| std::fs::copy(&out_exe, &tmp)).context("storing compiled program")?;
        }
        let lease = {
            let _write = cache.writes.lock();
            let mut t = cache.lock_leases();
            if cached_exe.is_file() {
                let _ = std::fs::remove_file(&tmp);
            } else {
                let size = std::fs::metadata(&tmp)?.len();
                let old_log = std::fs::metadata(&cached_log).map_or(0, |m| m.len());
                std::fs::write(&cached_log, &text)?;
                cache.record_write(old_log, text.len() as u64);
                retry_io(|| std::fs::rename(&tmp, &cached_exe)).context("storing compiled program")?;
                cache.record_write(0, size);
            }
            Lease::acquire(&cache, &mut t, &exe_name)
        };
        worker.preload(&cached_exe);
        if std::env::var_os("OIJ_DEBUG").is_some() {
            eprintln!("[w{}] stored {:?} total {} ms", worker.index(), req.files[0].1, t_enter.elapsed().as_millis());
        }
        Ok(BuildOutput::Ok { exe: cached_exe, log: text, lease, fresh: true })
    } else {
        match r.outcome {
            sandbox::Outcome::TimeLimit | sandbox::Outcome::IdleLimit => {
                text.push_str("\nCompilation time limit exceeded")
            }
            sandbox::Outcome::MemoryLimit => text.push_str("\nCompilation memory limit exceeded"),
            sandbox::Outcome::OutputLimit => text.push_str("\nCompiler output too long"),
            _ => {}
        }
        if text.trim().is_empty() {
            text = format!("Compiler failed: {}", r.describe());
        }
        {
            let _write = cache.writes.lock();
            let _leases = cache.lock_leases();
            let old_size = std::fs::metadata(&cached_fail).map_or(0, |m| m.len());
            std::fs::write(&cached_fail, &text)?;
            cache.record_write(old_size, text.len() as u64);
        }
        Ok(BuildOutput::Failed { log: text })
    }
}

fn cache_files(dir: &Path) -> impl Iterator<Item = std::fs::DirEntry> {
    std::fs::read_dir(dir).into_iter().flatten().flatten()
}

/// Number of files and bytes in a contest's compile cache.
pub fn cache_usage(cache_dir: &Path) -> (usize, u64) {
    cache_files(cache_dir)
        .filter_map(|e| e.metadata().ok().filter(|m| m.is_file()))
        .fold((0, 0), |(n, b), m| (n + 1, b + m.len()))
}

/// Delete a contest's compile cache. Results are kept; programs are compiled
/// again when they are next judged. Returns the files and bytes removed.
pub fn clear_cache(cache_dir: &Path) -> Result<(usize, u64)> {
    let Ok(rd) = std::fs::read_dir(cache_dir) else { return Ok((0, 0)) };
    let (mut n, mut bytes) = (0usize, 0u64);
    let mut failed = Vec::new();
    for e in rd.flatten() {
        let Ok(m) = e.metadata() else { continue };
        if !m.is_file() {
            continue;
        }
        // Right after judging, antivirus software or a program that is still
        // shutting down can hold an executable for a few seconds.
        let mut r = retry_io(|| std::fs::remove_file(e.path()));
        for _ in 0..6 {
            if r.is_ok() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(700));
            r = retry_io(|| std::fs::remove_file(e.path()));
        }
        match r {
            Ok(()) => {
                n += 1;
                bytes += m.len();
            }
            Err(err) => failed.push(format!("{}: {err}", e.path().display())),
        }
    }
    if !failed.is_empty() {
        anyhow::bail!("removed {n} file(s), but {} could not be deleted:\n{}", failed.len(), failed.join("\n"));
    }
    Ok((n, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split() {
        assert_eq!(split_args("-O2  -std=c++17 -DX=\"a b\""), vec!["-O2", "-std=c++17", "-DX=a b"]);
        assert!(split_args("   ").is_empty());
    }

    #[test]
    fn precompiled_header_is_generated_inside_the_build_sandbox() {
        sandbox::init_process();
        let compiler = detect_compilers().into_iter().find(|c| c.lang == Lang::Cpp).expect("MinGW C++ compiler");
        sandbox::Toolchain::grant_read(&compiler.toolchain_root()).unwrap();
        let work = crate::workspace::Workspace::new(1, false).unwrap();
        let cache = tempfile::tempdir().unwrap();
        let dir = ensure_pch(&work.workers[0], &compiler, &compiler.version(), &BuildLimits::default(), cache.path())
            .expect("AppContainer produced the precompiled header");
        assert!(dir.join("bits/stdc++.h.gch").metadata().unwrap().len() > 0);
    }

    #[test]
    fn eviction_reuses_releases_and_protects_queued_programs() {
        let dir = tempfile::tempdir().unwrap();
        let cache = CacheDirectory::open(dir.path()).unwrap();
        let ready = Path::new("ready.exe");
        let finished = Path::new("finished.exe");
        for name in [ready, finished] {
            std::fs::write(dir.path().join(name), [0; 100]).unwrap();
        }
        cache.track_usage(dir.path());
        let lease = |name| Lease::acquire(&cache, &mut cache.lock_leases(), name);
        let queued = lease(ready);
        drop(lease(finished));

        assert!(cache.make_room(dir.path(), 100, 100));
        assert!(!dir.path().join(finished).exists());
        assert_eq!(cache.debug_stats().0, 1, "only the initial usage scan");

        std::thread::scope(|scope| {
            for _ in 0..12 {
                let (cache, dir) = (&cache, &dir);
                scope.spawn(move || assert!(!cache.make_room(dir.path(), 1, 1)));
            }
        });
        assert_eq!(cache.debug_stats().0, 2, "only one attempt while the ready program is leased");
        assert_eq!(std::fs::read(dir.path().join(ready)).unwrap(), [0; 100]);
        drop(queued);
        assert!(cache.make_room(dir.path(), 1, 1));
        assert!(!dir.path().join(ready).exists());
        assert_eq!(cache.debug_stats().0, 2, "newly released program avoids a fallback scan");
    }
}
