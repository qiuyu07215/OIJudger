//! Parallel judging of many (contestant, problem) tasks.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use anyhow::{Context, Result};
use parking_lot::{Condvar, Mutex};

use crate::compile::{build, BuildOutput, BuildRequest, CacheDirectory, CompilerConfig, Lang, Lease};
use crate::judge::{
    has_time_limit_case, judge_prebuilt, prebuild, prebuild_planned, recheck_problem, CompilePlan, JudgeContext,
    Prebuilt, ProblemTools, Settings, Toolset,
};
use crate::model::{Contest, ContestDir, Problem};
use crate::result::{CaseResult, ProblemResult};
use crate::workspace::{Worker, Workspace};

pub const TESTLIB_H: &str = include_str!("../../../assets/testlib/testlib.h");

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Task {
    pub contestant: String,
    pub problem: String,
}

#[derive(Debug, Clone)]
pub enum Event {
    /// Compile phase progress: `done` of `total` programs (and helper
    /// checkers / interactors) prepared.
    Compiled {
        done: usize,
        total: usize,
    },
    /// Setup finished; `total` tasks will be judged by `workers` workers.
    Started {
        total: usize,
        workers: usize,
    },
    TaskStarted {
        worker: usize,
        task: Task,
    },
    Case {
        worker: usize,
        task: Task,
        subtask: usize,
        case: CaseResult,
    },
    TaskDone {
        worker: usize,
        result: ProblemResult,
    },
    /// Compiling paused (true) because the compile cache is over its limit,
    /// or resumed (false).
    CompilePaused(bool),
    /// Informational message (setup steps, warnings).
    Message(String),
    /// All tasks are judged; `total` of them with time-limit cases are now
    /// re-run one at a time (see `Settings::recheck_tle`).
    RecheckStarted {
        total: usize,
    },
    /// A task re-run by the recheck; `result` replaces the earlier one.
    Rechecked {
        worker: usize,
        result: ProblemResult,
        previous_label: String,
        previous_score: f64,
    },
}

impl Event {
    /// The result to save, if this event carries one.
    pub fn result(&self) -> Option<&ProblemResult> {
        match self {
            Event::TaskDone { result, .. } | Event::Rechecked { result, .. } => Some(result),
            _ => None,
        }
    }
}

pub struct Engine {
    pub dir: ContestDir,
    pub contest: Contest,
    pub settings: Settings,
    pub tools: Toolset,
}

fn file_stamp(h: &mut blake3::Hasher, p: &Path) {
    h.update(p.to_string_lossy().as_bytes());
    if let Ok(m) = std::fs::metadata(p) {
        h.update(&m.len().to_le_bytes());
        if let Ok(t) = m.modified() {
            if let Ok(d) = t.duration_since(std::time::UNIX_EPOCH) {
                h.update(&d.as_nanos().to_le_bytes());
            }
        }
    } else {
        h.update(b"missing");
    }
}

impl Engine {
    pub fn new(dir: ContestDir, contest: Contest, settings: Settings, compilers: Vec<CompilerConfig>) -> Engine {
        Engine { dir, contest, settings, tools: Toolset::new(compilers) }
    }

    /// Fingerprint of a problem's configuration, data files and judge
    /// settings. Results with a different fingerprint are stale. Data files
    /// are fingerprinted by size and modification time, which is cheap even
    /// for gigabytes of data.
    pub fn problem_hash(&self, p: &Problem) -> String {
        let mut h = blake3::Hasher::new();
        h.update(serde_json::to_string(p).unwrap_or_default().as_bytes());
        for (c, v) in &self.tools.compilers {
            h.update(c.args.as_bytes());
            h.update(v.as_bytes());
        }
        h.update(&[self.settings.patch_stack as u8]);
        h.update(&self.settings.output_limit_mb.to_le_bytes());
        let data = |rel: &str| self.dir.data_file(rel);
        for st in &p.subtasks {
            for c in &st.cases {
                file_stamp(&mut h, &data(&c.input));
                file_stamp(&mut h, &data(&c.output));
            }
        }
        let mut extra: Vec<String> = Vec::new();
        if let Some(c) = &p.checker {
            extra.push(c.path.clone());
        }
        if let Some(i) = &p.interactor {
            extra.push(i.clone());
        }
        if let Some(g) = &p.grader {
            extra.push(g.header_path.clone());
            extra.push(g.grader_path.clone());
        }
        if let Some(c) = &p.communication {
            extra.extend(c.interfaces.iter().cloned());
        }
        for e in extra.iter().filter(|e| !e.is_empty()) {
            file_stamp(&mut h, &data(e));
        }
        h.finalize().to_hex()[..32].to_string()
    }

    pub fn problem_hashes(&self) -> HashMap<String, String> {
        self.contest.problems.iter().map(|p| (p.name.clone(), self.problem_hash(p))).collect()
    }

    /// Make compiler installations readable from inside the sandbox.
    pub(crate) fn prepare_toolchains(&self, sink: &(dyn Fn(Event) + Sync)) -> Result<()> {
        let mut done: Vec<PathBuf> = Vec::new();
        for (c, _) in &self.tools.compilers {
            let root = c.toolchain_root();
            if done.contains(&root) {
                continue;
            }
            match sandbox::Toolchain::grant_read(&root) {
                Ok(true) => sink(Event::Message(format!("Granted sandbox read access to {}", root.display()))),
                Ok(false) => {}
                Err(e) => {
                    return Err(anyhow::anyhow!(
                        "Cannot make compiler directory {} readable inside the sandbox ({e}). \
                         Use a compiler in a folder you own (e.g. the portable bundle) or grant \
                         \"ALL APPLICATION PACKAGES\" read access to it.",
                        root.display()
                    ))
                }
            }
            done.push(root);
        }
        Ok(())
    }

    pub(crate) fn testlib_path(&self) -> Result<PathBuf> {
        let p = self.dir.state().join("testlib.h");
        if std::fs::read_to_string(&p).map(|s| s != TESTLIB_H).unwrap_or(true) {
            std::fs::create_dir_all(self.dir.state())?;
            std::fs::write(&p, TESTLIB_H)?;
        }
        Ok(p)
    }

    /// Compile (or locate) a checker / interactor given relative to `data/`.
    fn helper_program(
        &self,
        worker: &Worker,
        rel: &str,
        testlib: &Path,
        leases: &mut Vec<Arc<Lease>>,
    ) -> std::result::Result<PathBuf, String> {
        let src = self.dir.data_file(rel);
        if !src.is_file() {
            return Err(format!("{rel} not found"));
        }
        if src.extension().is_some_and(|e| e.eq_ignore_ascii_case("exe")) {
            return Ok(src);
        }
        let Some(lang) = Lang::from_path(&src) else { return Err(format!("{rel}: unsupported file type")) };
        let Some((compiler, version)) = self.tools.get(lang) else {
            return Err(format!("No compiler for {rel}"));
        };
        let name = src.file_name().unwrap().to_string_lossy().into_owned();
        let req = BuildRequest {
            files: vec![(src, name, true), (testlib.to_path_buf(), "testlib.h".into(), false)],
            compiler: compiler.clone(),
            extra_args: String::new(),
        };
        let mut limits = self.settings.build.clone();
        limits.cpu_ms = limits.cpu_ms.max(60_000); // testlib is heavy to compile
        match build(worker, &req, version, &self.dir.build_cache(), &limits) {
            Ok(BuildOutput::Ok { exe, lease, .. }) => {
                // Retain the helper for the lifetime of its ProblemTools.
                leases.push(Arc::new(lease));
                Ok(exe)
            }
            Ok(BuildOutput::Failed { log }) => Err(format!("{rel} failed to compile:\n{log}")),
            Err(e) => Err(format!("{rel}: {e:#}")),
        }
    }

    pub(crate) fn problem_tools(
        &self,
        worker: &Worker,
        p: &Problem,
        testlib: &Path,
        sink: &(dyn Fn(Event) + Sync),
    ) -> ProblemTools {
        let mut t = ProblemTools::default();
        if let Some(c) = &p.checker {
            let t0 = std::time::Instant::now();
            t.checker = Some(self.helper_program(worker, &c.path, testlib, &mut t.leases));
            sink(Event::Message(format!("Prepared checker for {} ({:.1}s)", p.name, t0.elapsed().as_secs_f64())));
        }
        if let Some(i) = &p.interactor {
            let t0 = std::time::Instant::now();
            t.interactor = Some(self.helper_program(worker, i, testlib, &mut t.leases));
            sink(Event::Message(format!("Prepared interactor for {} ({:.1}s)", p.name, t0.elapsed().as_secs_f64())));
        }
        t
    }

    /// Judge `tasks` in parallel. Every finished task is reported through
    /// `sink` (persisting results is the caller's job). Returns early when
    /// `cancel` is set; unfinished tasks produce no result.
    pub fn run(&self, tasks: Vec<Task>, sink: &(dyn Fn(Event) + Sync), cancel: &AtomicBool) -> Result<()> {
        if tasks.is_empty() {
            sink(Event::Started { total: 0, workers: 0 });
            return Ok(());
        }
        if cancel.load(Ordering::Relaxed) {
            return Ok(());
        }
        let t_start = std::time::Instant::now();
        let order = tasks;
        let want =
            if self.settings.workers == 0 { crate::workspace::default_worker_count() } else { self.settings.workers };
        let workers = want.min(order.len()).max(1);
        let logical = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
        // Overlapped: compilers get the cores the pinned judging workers do
        // not use, so they never share a core with a timed program; idle
        // judging workers compile too. Two-phase: compile everything on all
        // logical processors first, then judge.
        let (capacity, builder_mask) = if self.settings.overlap_compile {
            let mask = if self.settings.pin_cores { crate::workspace::spare_cpu_mask(workers) } else { 0 };
            let n = if mask != 0 {
                mask.count_ones() as usize
            } else if self.settings.pin_cores && workers <= sandbox::performance_core_masks().len() {
                0 // every core judges; the judging workers compile themselves
            } else {
                logical.saturating_sub(workers)
            };
            (n, mask)
        } else {
            (logical, 0)
        };
        let capacity =
            std::env::var("OIJ_BUILDERS").ok().and_then(|v| v.parse::<usize>().ok()).unwrap_or(capacity).min(32);

        let selected: HashSet<_> = order.iter().map(|task| task.problem.as_str()).collect();
        let mut helpers: Vec<_> = self
            .contest
            .problems
            .iter()
            .filter(|p| selected.contains(p.name.as_str()) && (p.checker.is_some() || p.interactor.is_some()))
            .collect();
        let helper_builds = helpers
            .iter()
            .flat_map(|p| p.checker.iter().map(|c| c.path.as_str()).chain(p.interactor.as_deref()))
            .map(|rel| self.dir.data_file(rel))
            .filter(|path| Lang::from_path(path).is_some_and(|lang| self.tools.get(lang).is_some() && path.is_file()))
            .collect::<HashSet<_>>()
            .len();

        // Discover only as many build requests as needed to size the pool.
        // The pipeline reuses these plans and discovers the remaining sources.
        let mut build_jobs = helper_builds;
        let mut plans = Vec::new();
        for t in &order {
            if build_jobs >= capacity.max(1) {
                break;
            }
            let plan = self
                .contest
                .problem(&t.problem)
                .map(|p| CompilePlan::new(&self.dir, &self.settings, &self.tools, &t.contestant, p));
            build_jobs += usize::from(plan.as_ref().is_some_and(|plan| plan.needs_builder(&self.tools)));
            plans.push(plan);
        }
        if build_jobs > 0 || !helpers.is_empty() {
            self.prepare_toolchains(sink)?;
        }
        let overlap = build_jobs > 0 && self.settings.overlap_compile;
        let builders = capacity.min(build_jobs);
        let builder_mask = if builders > 0 { builder_mask } else { 0 };
        let t_setup = std::time::Instant::now();
        let ws = Workspace::with_builders(workers, self.settings.pin_cores, builders, builder_mask)
            .context("setting up sandbox workers")?;
        if std::env::var_os("OIJ_DEBUG").is_some() {
            eprintln!(
                "sandbox setup: {} workers + {} builders (mask {:#x}, overlap {}) in {} ms",
                workers,
                builders,
                builder_mask,
                overlap,
                t_setup.elapsed().as_millis()
            );
        }

        let testlib = if helper_builds > 0 { self.testlib_path()? } else { self.dir.state().join("testlib.h") };
        let cells: HashMap<String, OnceLock<ProblemTools>> =
            self.contest.problems.iter().map(|p| (p.name.clone(), OnceLock::new())).collect();
        let problem_tools = |w: &Worker, p: &Problem| -> ProblemTools {
            match cells.get(&p.name) {
                Some(cell) => cell.get_or_init(|| self.problem_tools(w, p, &testlib, sink)).clone(),
                None => ProblemTools::default(),
            }
        };
        let problem_hashes = selected
            .into_iter()
            .filter_map(|name| {
                let problem = self.contest.problem(name)?;
                Some((name.to_string(), self.problem_hash(problem)))
            })
            .collect();
        let cache_dir = self.dir.build_cache();
        let limit = if overlap { self.settings.cache_limit_mb << 20 } else { 0 };
        let cache = if limit > 0 {
            let cache = CacheDirectory::open(&cache_dir)?;
            cache.track_usage(&cache_dir);
            Some(cache)
        } else {
            None
        };
        if std::env::var_os("OIJ_DEBUG").is_some() {
            eprintln!(
                "judge startup: {} ms (judge masks: {:?})",
                t_start.elapsed().as_millis(),
                ws.workers.iter().map(Worker::affinity).collect::<Vec<_>>()
            );
        }

        let ctx = JudgeContext {
            dir: &self.dir,
            settings: &self.settings,
            tools: &self.tools,
            problem_tools: &problem_tools,
            problem_hashes: &problem_hashes,
            cancel,
        };
        // Helpers for selected problems go first when there are build workers.
        if ws.builders.is_empty() {
            helpers.clear();
        }
        let compile_total = helpers.len() + order.len();
        let compiled = AtomicUsize::new(0);
        // Results with time-limit cases, re-run alone at the end.
        let recheck: Mutex<Vec<ProblemResult>> = Mutex::new(Vec::new());
        let note_compiled =
            || sink(Event::Compiled { done: compiled.fetch_add(1, Ordering::Relaxed) + 1, total: compile_total });
        let judge_one = |worker: &Worker, task: &Task, prepared: Option<Prebuilt>| {
            let Some(problem) = self.contest.problem(&task.problem) else { return };
            sink(Event::TaskStarted { worker: worker.index(), task: task.clone() });
            let mut on_case = |si: usize, c: &CaseResult| {
                sink(Event::Case { worker: worker.index(), task: task.clone(), subtask: si, case: c.clone() })
            };
            if let Some(result) = judge_prebuilt(&ctx, worker, &task.contestant, problem, prepared, &mut on_case) {
                if self.settings.recheck_tle && has_time_limit_case(&result) {
                    recheck.lock().push(result.clone());
                }
                sink(Event::TaskDone { worker: worker.index(), result });
            }
        };
        let prepare_task = |worker: &Worker, i: usize| -> Option<Prebuilt> {
            let task = &order[i];
            let problem = self.contest.problem(&task.problem)?;
            match plans.get(i) {
                Some(plan) => prebuild_planned(&ctx, worker, &task.contestant, problem, plan.as_ref()?),
                None => prebuild(&ctx, worker, &task.contestant, problem),
            }
        };
        let room_ns = AtomicU64::new(0);
        let make_room = || -> bool {
            let Some(cache) = &cache else { return true };
            let _t = TimeGuard(&room_ns, std::time::Instant::now());
            cache.make_room(&cache_dir, limit, limit / 10 * 9)
        };
        let paused = AtomicBool::new(false);
        let note_pause = |pause: bool| {
            if paused.swap(pause, Ordering::Relaxed) != pause {
                sink(Event::CompilePaused(pause));
                sink(Event::Message(if pause {
                    format!(
                        "Compile cache is over the limit ({} MB): compiling paused until judged programs are removed",
                        limit >> 20
                    )
                } else {
                    "Compiling resumed".to_string()
                }));
            }
        };

        if overlap {
            sink(Event::Compiled { done: 0, total: compile_total });
            sink(Event::Started { total: order.len(), workers: ws.workers.len() });
            let n = order.len();
            let sched =
                Mutex::new(Schedule { next_helper: 0, next_build: 0, building: 0, judging: 0, ready: VecDeque::new() });
            let wake = Condvar::new();
            std::thread::scope(|s| {
                for builder in &ws.builders {
                    let (sched, wake, helpers) = (&sched, &wake, &helpers);
                    let (prebuild, problem_tools, note_compiled) = (&prepare_task, &problem_tools, &note_compiled);
                    let (make_room, note_pause) = (&make_room, &note_pause);
                    s.spawn(move || {
                        while !cancel.load(Ordering::Relaxed) {
                            let more = {
                                let q = sched.lock();
                                q.next_helper < helpers.len() || q.next_build < n
                            };
                            if !more {
                                break;
                            }
                            // Cache full: wait for judging to free programs, unless
                            // nothing is in flight that could (then go on regardless).
                            if !make_room() {
                                let mut q = sched.lock();
                                if q.next_helper >= helpers.len()
                                    && !(q.ready.is_empty() && q.building == 0 && q.judging == 0)
                                {
                                    note_pause(true);
                                    wake.wait_for(&mut q, std::time::Duration::from_millis(500));
                                    continue;
                                }
                            } else {
                                note_pause(false);
                            }
                            let job = {
                                let mut q = sched.lock();
                                if q.next_helper < helpers.len() {
                                    q.next_helper += 1;
                                    Err(q.next_helper - 1)
                                } else if q.next_build < n {
                                    q.next_build += 1;
                                    q.building += 1;
                                    Ok(q.next_build - 1)
                                } else {
                                    break;
                                }
                            };
                            match job {
                                Err(h) => {
                                    problem_tools(builder, helpers[h]);
                                }
                                Ok(i) => {
                                    let prepared = prebuild(builder, i);
                                    let mut q = sched.lock();
                                    q.building -= 1;
                                    q.ready.push_back((i, prepared));
                                    wake.notify_all();
                                }
                            }
                            note_compiled();
                        }
                        // Let waiting judges see that nothing more is coming.
                        let _q = sched.lock();
                        wake.notify_all();
                    });
                }
                for worker in &ws.workers {
                    let (sched, wake, order) = (&sched, &wake, &order);
                    let (prebuild, judge_one, note_compiled) = (&prepare_task, &judge_one, &note_compiled);
                    let (make_room, note_pause) = (&make_room, &note_pause);
                    s.spawn(move || loop {
                        let job = loop {
                            let mut q = sched.lock();
                            if cancel.load(Ordering::Relaxed) {
                                break None;
                            }
                            if let Some((i, prepared)) = q.ready.pop_front() {
                                q.judging += 1;
                                break Some((i, prepared, false));
                            }
                            // Nothing compiled is waiting: compile the next one here
                            // rather than idle (if the cache has room).
                            if q.next_build < n {
                                let idle = q.building == 0 && q.judging == 0;
                                drop(q);
                                let room = make_room();
                                let mut q = sched.lock();
                                if room || idle {
                                    if room {
                                        note_pause(false);
                                    }
                                    if q.next_build < n {
                                        q.next_build += 1;
                                        q.judging += 1;
                                        break Some((q.next_build - 1, None, true));
                                    }
                                    continue;
                                }
                                note_pause(true);
                                wake.wait_for(&mut q, std::time::Duration::from_millis(500));
                                continue;
                            }
                            if q.building == 0 {
                                break None;
                            }
                            wake.wait_for(&mut q, std::time::Duration::from_millis(200));
                        };
                        let Some((i, mut prepared, compile)) = job else { break };
                        if compile {
                            prepared = prebuild(worker, i);
                            note_compiled();
                        }
                        judge_one(worker, &order[i], prepared);
                        // The program may now be evicted; paused compilers can retry.
                        sched.lock().judging -= 1;
                        wake.notify_all();
                    });
                }
            });
            // Release queued programs left after cancellation before trimming.
            drop(sched);
            self.recheck(&ws.workers[0], &ctx, std::mem::take(&mut *recheck.lock()), sink, cancel);
            if let Some(cache) = &cache {
                cache.make_room(&cache_dir, limit, limit);
                if std::env::var_os("OIJ_DEBUG").is_some() {
                    let (scans, lease_wait_ns) = cache.debug_stats();
                    eprintln!(
                        "cache limit: {} ms spent making room, {scans} directory scans, {lease_wait_ns} ns lease lock wait",
                        room_ns.load(Ordering::Relaxed) / 1_000_000
                    );
                }
            }
            return Ok(());
        }

        let prepared: Vec<Mutex<Option<Prebuilt>>> =
            if ws.builders.is_empty() { Vec::new() } else { (0..order.len()).map(|_| Mutex::new(None)).collect() };
        if !ws.builders.is_empty() {
            let next = AtomicUsize::new(0);
            sink(Event::Compiled { done: 0, total: compile_total });
            std::thread::scope(|s| {
                for builder in &ws.builders {
                    let (prepared, helpers, next, problem_tools) = (&prepared, &helpers, &next, &problem_tools);
                    let (prebuild, note_compiled) = (&prepare_task, &note_compiled);
                    s.spawn(move || {
                        while !cancel.load(Ordering::Relaxed) {
                            let i = next.fetch_add(1, Ordering::Relaxed);
                            if i < helpers.len() {
                                problem_tools(builder, helpers[i]);
                            } else {
                                let i = i - helpers.len();
                                let Some(result) = prepared.get(i) else { break };
                                *result.lock() = prebuild(builder, i);
                            }
                            note_compiled();
                        }
                    });
                }
            });
        }
        if cancel.load(Ordering::Relaxed) {
            return Ok(());
        }

        sink(Event::Started { total: order.len(), workers: ws.workers.len() });
        let next_task = AtomicUsize::new(0);
        std::thread::scope(|s| {
            for worker in &ws.workers {
                let (order, next_task, judge_one) = (&order, &next_task, &judge_one);
                let (prepared, prebuild) = (&prepared, &prepare_task);
                s.spawn(move || {
                    while !cancel.load(Ordering::Relaxed) {
                        let i = next_task.fetch_add(1, Ordering::Relaxed);
                        let Some(task) = order.get(i) else { break };
                        let program = prepared.get(i).map_or_else(|| prebuild(worker, i), |p| p.lock().take());
                        judge_one(worker, task, program);
                    }
                });
            }
        });
        self.recheck(&ws.workers[0], &ctx, std::mem::take(&mut *recheck.lock()), sink, cancel);
        Ok(())
    }

    /// Re-run, one task at a time on one worker while nothing else runs,
    /// the time-limit cases of `results`.
    fn recheck(
        &self,
        worker: &Worker,
        ctx: &JudgeContext,
        mut results: Vec<ProblemResult>,
        sink: &(dyn Fn(Event) + Sync),
        cancel: &AtomicBool,
    ) {
        if results.is_empty() || cancel.load(Ordering::Relaxed) {
            return;
        }
        results.sort_by(|a, b| (&a.contestant, &a.problem).cmp(&(&b.contestant, &b.problem)));
        sink(Event::RecheckStarted { total: results.len() });
        sink(Event::Message(format!(
            "Re-running the time-limit cases of {} task(s) one at a time (parallel judging can slow programs down)",
            results.len()
        )));
        let t0 = std::time::Instant::now();
        let mut changed = 0;
        for prev in results {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let Some(problem) = self.contest.problem(&prev.problem) else { continue };
            let task = Task { contestant: prev.contestant.clone(), problem: prev.problem.clone() };
            sink(Event::TaskStarted { worker: worker.index(), task: task.clone() });
            let mut on_case = |si: usize, c: &CaseResult| {
                sink(Event::Case { worker: worker.index(), task: task.clone(), subtask: si, case: c.clone() })
            };
            let Some(result) = recheck_problem(ctx, worker, &prev.contestant, problem, &prev, &mut on_case) else {
                return; // cancelled
            };
            if result.score != prev.score {
                changed += 1;
                sink(Event::Message(format!(
                    "Recheck: {} {} {} -> {}",
                    prev.contestant, prev.problem, prev.score, result.score
                )));
            }
            sink(Event::Rechecked {
                worker: worker.index(),
                previous_label: prev.label().to_string(),
                previous_score: prev.score,
                result,
            });
        }
        sink(Event::Message(format!(
            "Recheck finished in {:.1}s: {changed} score(s) changed",
            t0.elapsed().as_secs_f64()
        )));
    }
}

/// Shared state of the overlapped compile / judge pipeline.
struct Schedule {
    /// Next helper (checker / interactor) to build.
    next_helper: usize,
    /// Next task to compile.
    next_build: usize,
    /// Tasks being compiled by compile workers.
    building: usize,
    /// Tasks being compiled or judged by judging workers.
    judging: usize,
    /// Compiled tasks waiting for judging, with their diagnostics and leases.
    ready: VecDeque<(usize, Option<Prebuilt>)>,
}

/// Adds the time since `.1` to `.0` when dropped.
struct TimeGuard<'a>(&'a AtomicU64, std::time::Instant);

impl Drop for TimeGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_add(self.1.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }
}
