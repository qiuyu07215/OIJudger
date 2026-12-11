//! Judging one (contestant, problem) pair.

use std::collections::HashMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result};

use crate::checker::{run_checker, CheckerLimits};
use crate::compare::compare_files;
use crate::compile::{
    build_with_inputs, hash_source, BuildLimits, BuildOutput, BuildRequest, CompilerConfig, Lang, Lease,
};
use crate::discover::{find_answer, find_source};
use crate::model::{Case, ContestDir, Problem, ProblemKind};
use crate::result::{now, round_score, CaseResult, ProblemResult, Status, SubtaskResult, Verdict};
use crate::workspace::{retry_io, Worker};

/// Judge-wide settings.
#[derive(Debug, Clone)]
pub struct Settings {
    /// Number of parallel workers; 0 = automatic.
    pub workers: usize,
    /// Pin workers to distinct performance cores.
    pub pin_cores: bool,
    /// Judge each submission as soon as it is compiled instead of compiling
    /// everything first. Compilers then run on the cores not used for
    /// timing (and on idle judging workers).
    pub overlap_compile: bool,
    /// Compile cache size limit in MB (0 = unlimited). When the cache grows
    /// past it while compiling and judging overlap, compiling pauses until
    /// programs that were already judged have been removed from the cache.
    pub cache_limit_mb: u64,
    /// Raise the stack reserve of contestant programs to the memory limit.
    pub patch_stack: bool,
    /// Stop at the first case that is not fully accepted (ICPC); the rest
    /// are reported as skipped.
    pub stop_on_failure: bool,
    /// After a batch, run the time-limit cases again one at a time: judging
    /// in parallel slows down memory-heavy programs (shared memory
    /// bandwidth), which LemonLime, judging one program at a time, never sees.
    pub recheck_tle: bool,
    pub output_limit_mb: u64,
    pub build: BuildLimits,
    pub checker: CheckerLimits,
}

/// Default compile cache limit: 10 GB.
pub const DEFAULT_CACHE_LIMIT_MB: u64 = 10 * 1024;

impl Default for Settings {
    fn default() -> Self {
        Settings {
            workers: 0,
            pin_cores: true,
            overlap_compile: true,
            cache_limit_mb: DEFAULT_CACHE_LIMIT_MB,
            patch_stack: true,
            stop_on_failure: false,
            recheck_tle: true,
            output_limit_mb: 256,
            build: BuildLimits::default(),
            checker: CheckerLimits::default(),
        }
    }
}

/// Configured compilers with their version strings.
#[derive(Debug, Clone, Default)]
pub struct Toolset {
    pub compilers: Vec<(CompilerConfig, String)>,
    /// `PATH` for judged programs, checkers and interactors: the compilers'
    /// runtime DLL folders, then System32 (see [`crate::compile::runtime_path`]).
    pub runtime_path: std::ffi::OsString,
}

impl Toolset {
    pub fn new(configs: Vec<CompilerConfig>) -> Toolset {
        let runtime_path = crate::compile::runtime_path(&configs);
        Toolset {
            compilers: configs
                .into_iter()
                .map(|c| {
                    let v = c.version();
                    (c, v)
                })
                .collect(),
            runtime_path,
        }
    }
    pub fn get(&self, lang: Lang) -> Option<&(CompilerConfig, String)> {
        self.compilers.iter().find(|(c, _)| c.lang == lang)
    }
}

/// Precompiled helper programs of a problem.
#[derive(Debug, Clone, Default)]
pub struct ProblemTools {
    /// Checker executable, or the reason it is unavailable.
    pub checker: Option<std::result::Result<PathBuf, String>>,
    pub interactor: Option<std::result::Result<PathBuf, String>>,
    pub(crate) leases: Vec<std::sync::Arc<Lease>>,
}

pub struct JudgeContext<'a> {
    pub dir: &'a ContestDir,
    pub settings: &'a Settings,
    pub tools: &'a Toolset,
    /// Checker / interactor of a problem, prepared on first use (possibly
    /// by the calling worker; concurrent callers wait for it).
    pub problem_tools: &'a (dyn Fn(&Worker, &Problem) -> ProblemTools + Sync),
    pub problem_hashes: &'a HashMap<String, String>,
    pub cancel: &'a AtomicBool,
}

const STDOUT_NAME: &str = "__oij_stdout";
const STDERR_NAME: &str = "__oij_stderr";

/// Hash of everything a contestant submitted for a problem.
pub fn source_fingerprint(dir: &ContestDir, contestant: &str, problem: &Problem) -> String {
    let mut h = blake3::Hasher::new();
    let mut any = false;
    let mut add = |p: Option<PathBuf>, h: &mut blake3::Hasher| {
        if let Some(p) = p {
            if let Ok(data) = std::fs::read(&p) {
                hash_source(h, &p, &data);
                any = true;
            }
        }
    };
    match problem.kind {
        ProblemKind::Answer => {
            for st in &problem.subtasks {
                for c in &st.cases {
                    add(find_answer(dir, contestant, problem, &answer_file_name(problem, c)), &mut h);
                }
            }
        }
        ProblemKind::Communication => {
            let names = problem.communication.as_ref().map(|c| c.sources.clone()).unwrap_or_default();
            for n in names {
                add(find_source(dir, contestant, problem, &n), &mut h);
            }
        }
        _ => add(find_source(dir, contestant, problem, problem.source_name()), &mut h),
    }
    if any {
        h.finalize().to_hex()[..32].to_string()
    } else {
        String::new()
    }
}

fn answer_file_name(problem: &Problem, case: &Case) -> String {
    let file = Path::new(&case.input).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    format!("{file}.{}", problem.answer_ext())
}

fn tail(path: &Path, max: usize) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let read = || -> std::io::Result<Vec<u8>> {
        let mut file = File::open(path)?;
        let start = file.metadata()?.len().saturating_sub(max as u64);
        file.seek(SeekFrom::Start(start))?;
        let mut data = Vec::new();
        file.take(max as u64).read_to_end(&mut data)?;
        Ok(data)
    };
    let data = if sandbox::is_single_link_file(path) { read().unwrap_or_default() } else { Vec::new() };
    String::from_utf8_lossy(&data).trim().to_string()
}

fn case_result(case: &Case, verdict: Verdict, ratio: f64, message: impl Into<String>) -> CaseResult {
    CaseResult { input: case.input.clone(), verdict, ratio, time_ms: 0, memory_kb: 0, message: message.into() }
}

pub fn judge_problem(
    ctx: &JudgeContext,
    worker: &Worker,
    contestant: &str,
    problem: &Problem,
    on_case: &mut dyn FnMut(usize, &CaseResult),
) -> Option<ProblemResult> {
    judge_prebuilt(ctx, worker, contestant, problem, None, on_case)
}

pub(crate) fn judge_prebuilt(
    ctx: &JudgeContext,
    worker: &Worker,
    contestant: &str,
    problem: &Problem,
    prepared: Option<Prebuilt>,
    on_case: &mut dyn FnMut(usize, &CaseResult),
) -> Option<ProblemResult> {
    judge_with(ctx, worker, contestant, problem, None, prepared, on_case)
}

/// Judge again, alone, the cases of `previous` that hit the time limit;
/// other results are kept. A task's remaining time-limit cases are not
/// re-run once one is still over the limit (the program is slow, not slowed
/// down). Cases that were skipped because a re-run case failed before are
/// run now if needed.
pub fn recheck_problem(
    ctx: &JudgeContext,
    worker: &Worker,
    contestant: &str,
    problem: &Problem,
    previous: &ProblemResult,
    on_case: &mut dyn FnMut(usize, &CaseResult),
) -> Option<ProblemResult> {
    judge_with(ctx, worker, contestant, problem, Some(previous), None, on_case)
}

/// Does `r` have a case worth re-running alone?
pub fn has_time_limit_case(r: &ProblemResult) -> bool {
    r.status == Status::Judged && r.subtasks.iter().flat_map(|s| &s.cases).any(|c| c.verdict == Verdict::TLE)
}

#[allow(clippy::too_many_arguments)]
fn judge_with(
    ctx: &JudgeContext,
    worker: &Worker,
    contestant: &str,
    problem: &Problem,
    previous: Option<&ProblemResult>,
    prepared: Option<Prebuilt>,
    on_case: &mut dyn FnMut(usize, &CaseResult),
) -> Option<ProblemResult> {
    if ctx.cancel.load(Ordering::Relaxed) {
        return None;
    }
    let mut source_hash = None;
    let full = problem.full_score();
    let mut res = match judge_inner(ctx, worker, contestant, problem, previous, prepared, &mut source_hash, on_case) {
        Ok(Some(r)) => r,
        Ok(None) => return None,
        Err(e) => ProblemResult::empty(contestant, &problem.name, full, Status::SystemError, format!("{e:#}")),
    };
    if ctx.cancel.load(Ordering::Relaxed) {
        return None;
    }
    res.source_hash = source_hash.unwrap_or_else(|| source_fingerprint(ctx.dir, contestant, problem));
    res.problem_hash = ctx.problem_hashes.get(&problem.name).cloned().unwrap_or_default();
    res.judged_at = now();
    Some(res)
}

enum Runner {
    /// A cached executable, or a grader with programs staged for each case.
    Program { exe: String, programs: Vec<(PathBuf, String, Lease)> },
    /// Answer files submitted by the contestant.
    Answers,
}

#[allow(clippy::too_many_arguments)]
fn judge_inner(
    ctx: &JudgeContext,
    worker: &Worker,
    contestant: &str,
    problem: &Problem,
    previous: Option<&ProblemResult>,
    prepared: Option<Prebuilt>,
    source_hash: &mut Option<String>,
    on_case: &mut dyn FnMut(usize, &CaseResult),
) -> Result<Option<ProblemResult>> {
    let full = problem.full_score();
    let empty = |status, msg: String| Ok(Some(ProblemResult::empty(contestant, &problem.name, full, status, msg)));
    let prepared = prepared.map(|p| {
        *source_hash = Some(p.source_hash);
        p.program
    });

    let tools = (ctx.problem_tools)(worker, problem);
    if let Some(Err(e)) = &tools.checker {
        return empty(Status::SystemError, format!("Checker unavailable: {e}"));
    }
    if let Some(Err(e)) = &tools.interactor {
        return empty(Status::SystemError, format!("Interactor unavailable: {e}"));
    }

    let mut compile_log = String::new();
    // Dropped in reverse order: the grant is revoked before the lease ends.
    let mut _exe_lease: Option<Lease> = None; // keeps the program in the cache
    let mut _exe_grant: Option<ExeGrant> = None; // held until judging ends
    let runner = if problem.kind == ProblemKind::Answer {
        let any = problem
            .subtasks
            .iter()
            .flat_map(|s| &s.cases)
            .any(|c| find_answer(ctx.dir, contestant, problem, &answer_file_name(problem, c)).is_some());
        if !any {
            return empty(Status::NoSource, "No answer files found".into());
        }
        Runner::Answers
    } else {
        let program = match prepared {
            Some(program) => program,
            None => {
                let Some(p) = prebuild(ctx, worker, contestant, problem) else { return Ok(None) };
                *source_hash = Some(p.source_hash);
                p.program
            }
        };
        if ctx.cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        match program {
            Err((status, message)) => return empty(status, message),
            Ok(CompiledProgram::Single { exe, log, lease }) => {
                compile_log = log;
                _exe_lease = Some(lease);
                worker.fresh_run_dir()?;
                // Run the cached program in place to avoid rescanning a copy.
                _exe_grant = Some(ExeGrant::new(worker, &exe)?);
                Runner::Program { exe: exe.to_string_lossy().into_owned(), programs: Vec::new() }
            }
            Ok(CompiledProgram::Multi { programs, log }) => {
                compile_log = log;
                Runner::Program { exe: "grader.exe".into(), programs }
            }
        }
    };

    // Earlier test cases are reusable only for the same compiled source.
    let previous = previous.filter(|p| source_hash.as_ref().is_none_or(|hash| *hash == p.source_hash));

    let mut effective: Vec<f64> = Vec::with_capacity(problem.subtasks.len());
    let mut subtasks = Vec::with_capacity(problem.subtasks.len());
    let mut time_ms = 0u64;
    let mut stopped = false;
    // Recheck: earlier case results, and whether a re-run case was still too slow.
    let previous_case = |si: usize, ci: usize| previous.and_then(|p| p.subtasks.get(si)).and_then(|s| s.cases.get(ci));
    let mut still_slow = false;
    for (si, st) in problem.subtasks.iter().enumerate() {
        let dep = st.depends.iter().filter_map(|&d| effective.get(d - 1)).fold(1.0f64, |a, &b| a.min(b));
        let mut own = if st.cases.is_empty() { 0.0 } else { 1.0f64 };
        let mut cases = Vec::with_capacity(st.cases.len());
        for (ci, case) in st.cases.iter().enumerate() {
            if ctx.cancel.load(Ordering::Relaxed) {
                return Ok(None);
            }
            if dep <= 0.0 {
                cases.push(case_result(case, Verdict::Skipped, 0.0, "Dependency failed"));
                continue;
            }
            if own <= 0.0 || stopped {
                if stopped {
                    // Not run because an earlier case failed (ICPC): no points.
                    own = 0.0;
                }
                cases.push(case_result(case, Verdict::Skipped, 0.0, ""));
                continue;
            }
            let old = previous_case(si, ci);
            let rerun = match old {
                None => true,
                Some(o) => o.verdict == Verdict::Skipped || (o.verdict == Verdict::TLE && !still_slow),
            };
            let r = if rerun {
                let r = match &runner {
                    Runner::Program { exe, programs } => {
                        run_case(ctx, worker, problem, &tools, exe, programs, st.score, st, case)
                    }
                    Runner::Answers => answer_case(ctx, worker, contestant, problem, &tools, st.score, case),
                }
                .unwrap_or_else(|e| case_result(case, Verdict::SystemError, 0.0, format!("{e:#}")));
                still_slow |= old.is_some_and(|o| o.verdict == Verdict::TLE) && r.verdict == Verdict::TLE;
                on_case(si, &r);
                r
            } else {
                old.cloned().unwrap_or_else(|| case_result(case, Verdict::SystemError, 0.0, ""))
            };
            own = own.min(r.ratio);
            stopped |= ctx.settings.stop_on_failure && r.ratio < 1.0;
            time_ms += r.time_ms;
            cases.push(r);
        }
        let eff = own.min(dep);
        effective.push(eff);
        subtasks.push(SubtaskResult { score: round_score(st.score * eff), full: st.score, cases });
    }
    let score = round_score(subtasks.iter().map(|s| s.score).sum());
    Ok(Some(ProblemResult {
        contestant: contestant.into(),
        problem: problem.name.clone(),
        status: Status::Judged,
        score,
        full,
        time_ms,
        message: compile_log.trim().to_string(),
        subtasks,
        source_hash: String::new(),
        problem_hash: String::new(),
        judged_at: 0,
    }))
}

pub(crate) struct Prebuilt {
    source_hash: String,
    program: Result<CompiledProgram, (Status, String)>,
}

enum CompiledProgram {
    Single { exe: PathBuf, log: String, lease: Lease },
    Multi { programs: Vec<(PathBuf, String, Lease)>, log: String },
}

pub(crate) enum CompilePlan {
    Answer,
    Single { request: BuildRequest, sources: usize },
    Multi(MultiRequest),
    Unavailable(Status, String),
}

impl CompilePlan {
    pub(crate) fn new(
        dir: &ContestDir,
        settings: &Settings,
        tools: &Toolset,
        contestant: &str,
        problem: &Problem,
    ) -> Self {
        if problem.kind == ProblemKind::Answer {
            return Self::Answer;
        }
        if is_multi_program(problem) {
            return match multi_request(dir, contestant, problem) {
                Ok(request) => Self::Multi(request),
                Err(msg) => Self::Unavailable(Status::SystemError, msg),
            };
        }
        match build_request(dir, settings, tools, contestant, problem) {
            Ok(Some(request)) => {
                let sources = if problem.kind == ProblemKind::Communication {
                    problem.communication.as_ref().map_or(0, |comm| comm.sources.len())
                } else {
                    1
                };
                Self::Single { request, sources }
            }
            Ok(None) => Self::Unavailable(Status::NoSource, "Source file not found".into()),
            Err(msg) => Self::Unavailable(Status::SystemError, msg),
        }
    }

    pub(crate) fn needs_builder(&self, tools: &Toolset) -> bool {
        match self {
            Self::Single { .. } => true,
            Self::Multi(request) => request
                .sources
                .first()
                .and_then(|(_, path)| path.as_deref())
                .is_some_and(|p| tools.get(Lang::from_path(p).unwrap_or(Lang::Cpp)).is_some()),
            Self::Answer | Self::Unavailable(..) => false,
        }
    }
}

/// Prepare the program and its diagnostics for the judging worker.
pub(crate) fn prebuild(ctx: &JudgeContext, worker: &Worker, contestant: &str, problem: &Problem) -> Option<Prebuilt> {
    if ctx.cancel.load(Ordering::Relaxed) {
        return None;
    }
    prebuild_planned(
        ctx,
        worker,
        contestant,
        problem,
        &CompilePlan::new(ctx.dir, ctx.settings, ctx.tools, contestant, problem),
    )
}

pub(crate) fn prebuild_planned(
    ctx: &JudgeContext,
    worker: &Worker,
    contestant: &str,
    problem: &Problem,
    plan: &CompilePlan,
) -> Option<Prebuilt> {
    if ctx.cancel.load(Ordering::Relaxed) {
        return None;
    }
    let mut source_hash = None;
    let system_error = |e: anyhow::Error| (Status::SystemError, format!("{e:#}"));
    let program = match plan {
        CompilePlan::Answer => return None,
        CompilePlan::Multi(request) => {
            prepare_multi(ctx, worker, problem, request, &mut source_hash).unwrap_or_else(|e| Err(system_error(e)))
        }
        CompilePlan::Unavailable(status, msg) => {
            if *status == Status::NoSource && problem.kind != ProblemKind::Communication {
                source_hash = Some(String::new());
            }
            Err((*status, msg.clone()))
        }
        CompilePlan::Single { request, sources } => (|| {
            let inputs = request.read_inputs().map_err(system_error)?;
            source_hash = Some(inputs.source_hash(request, *sources));
            let (_, version) = ctx.tools.get(request.compiler.lang).expect("configured compiler");
            match build_with_inputs(worker, request, &inputs, version, &ctx.dir.build_cache(), &ctx.settings.build)
                .map_err(system_error)?
            {
                BuildOutput::Failed { log } => Err((Status::CompileError, log)),
                BuildOutput::Ok { exe, log, lease, .. } => Ok(CompiledProgram::Single { exe, log, lease }),
            }
        })(),
    };
    if ctx.cancel.load(Ordering::Relaxed) {
        return None;
    }
    let source_hash = source_hash.unwrap_or_else(|| source_fingerprint(ctx.dir, contestant, problem));
    Some(Prebuilt { source_hash, program })
}

fn build_request(
    dir: &ContestDir,
    settings: &Settings,
    tools: &Toolset,
    contestant: &str,
    problem: &Problem,
) -> std::result::Result<Option<BuildRequest>, String> {
    let data = |rel: &str| dir.data_file(rel);
    let file_name = |p: &Path| p.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let mut files: Vec<(PathBuf, String, bool)> = Vec::new();
    let lang;
    match problem.kind {
        ProblemKind::Communication => {
            let comm = problem.communication.clone().unwrap_or_default();
            let mut main_lang = None;
            for n in &comm.sources {
                let Some(src) = find_source(dir, contestant, problem, n) else { return Ok(None) };
                main_lang = main_lang.or(Lang::from_path(&src));
                files.push((src.clone(), file_name(&src), Lang::from_path(&src).is_some()));
            }
            if files.is_empty() {
                return Err("Communication problem has no source files configured".into());
            }
            for i in &comm.interfaces {
                let p = data(i);
                if !p.is_file() {
                    return Err(format!("Interface file not found: {i}"));
                }
                files.push((p.clone(), file_name(&p), Lang::from_path(&p).is_some()));
            }
            lang = main_lang.unwrap_or(Lang::Cpp);
        }
        _ => {
            let Some(src) = find_source(dir, contestant, problem, problem.source_name()) else {
                return Ok(None);
            };
            lang = Lang::from_path(&src).unwrap_or(Lang::Cpp);
            let ext = src.extension().unwrap_or_default().to_string_lossy().to_ascii_lowercase();
            files.push((src, format!("{}.{ext}", problem.source_name()), true));
            if problem.kind == ProblemKind::Interactive {
                if let Some(g) = &problem.grader {
                    if !g.header_path.is_empty() {
                        let p = data(&g.header_path);
                        if !p.is_file() {
                            return Err(format!("Interaction header not found: {}", g.header_path));
                        }
                        let name = if g.header_name.is_empty() { file_name(&p) } else { g.header_name.clone() };
                        files.push((p, name, false));
                    }
                    if !g.grader_path.is_empty() {
                        let p = data(&g.grader_path);
                        if !p.is_file() {
                            return Err(format!("Grader not found: {}", g.grader_path));
                        }
                        files.push((p.clone(), file_name(&p), true));
                    }
                }
            }
        }
    }
    let Some((compiler, _)) = tools.get(lang) else {
        return Err(format!("No compiler configured for {lang:?}"));
    };
    let compiler = problem_compiler(problem, compiler);
    let mut extra_args = problem.compile_args.clone();
    if settings.patch_stack {
        // Windows gives programs a 2 MB stack by default; make the stack as
        // large as the memory limit, like on Linux judges.
        extra_args.push_str(&format!(" -Wl,--stack,{}", problem.max_memory_mb() << 20));
    }
    Ok(Some(BuildRequest { files, compiler, extra_args }))
}

/// `compiler` with the problem's own arguments, if it sets any for the language.
fn problem_compiler(problem: &Problem, compiler: &CompilerConfig) -> CompilerConfig {
    let mut c = compiler.clone();
    if let Some(args) = problem.compile_flags.get(c.lang) {
        c.args = args.to_string();
    }
    c
}

/// Score a produced output file (checker or built-in comparator).
fn evaluate(
    ctx: &JudgeContext,
    worker: &Worker,
    problem: &Problem,
    tools: &ProblemTools,
    input: &Path,
    output: &Path,
    answer: &Path,
    full: f64,
) -> Result<(Verdict, f64, String)> {
    if let Some(Ok(checker)) = &tools.checker {
        let kind = problem.checker.as_ref().map(|c| c.kind).unwrap_or_default();
        let r = run_checker(
            worker,
            checker,
            kind,
            input,
            output,
            answer,
            full,
            &ctx.settings.checker,
            &ctx.tools.runtime_path,
        )?;
        return Ok((r.verdict, r.ratio, r.message));
    }
    let c = compare_files(problem.comparator, problem.real_eps, output, answer)
        .with_context(|| format!("comparing with {}", answer.display()))?;
    Ok(if c.ok { (Verdict::AC, 1.0, String::new()) } else { (Verdict::WA, 0.0, c.message) })
}

#[allow(clippy::too_many_arguments)]
fn run_case(
    ctx: &JudgeContext,
    worker: &Worker,
    problem: &Problem,
    tools: &ProblemTools,
    exe: &str,
    programs: &[(PathBuf, String, Lease)],
    full: f64,
    st: &crate::model::Subtask,
    case: &Case,
) -> Result<CaseResult> {
    let input = ctx.dir.data_file(&case.input);
    let answer = ctx.dir.data_file(&case.output);
    if !input.is_file() {
        return Ok(case_result(case, Verdict::SystemError, 0.0, format!("Input file not found: {}", case.input)));
    }
    if !answer.is_file() {
        return Ok(case_result(case, Verdict::SystemError, 0.0, format!("Answer file not found: {}", case.output)));
    }
    let run_dir = if programs.is_empty() {
        let dir = worker.run_dir();
        worker.clean_dir(&dir)?;
        dir
    } else {
        // All programs share a writable directory. Restore executable images
        // from the leased cache before every case.
        let dir = worker.fresh_run_dir()?;
        for (exe, name, _) in programs {
            let dst = dir.join(name);
            retry_io(|| std::fs::copy(exe, &dst)).with_context(|| format!("copying {}", exe.display()))?;
            if ctx.settings.patch_stack {
                sandbox::set_stack_reserve(&dst, problem.max_memory_mb() << 20)?;
            }
        }
        dir
    };

    let mut limits = sandbox::Limits::program(st.time_ms, st.memory_mb << 20);
    limits.max_processes = programs.len().saturating_add(1) as u32;
    limits.output_bytes = ctx.settings.output_limit_mb << 20;
    limits.affinity = worker.affinity();
    let stderr_path = run_dir.join(STDERR_NAME);
    // `exe` is either a name in the run directory or an absolute path.
    let mut spec = sandbox::RunSpec::new(run_dir.join(exe), &run_dir, limits);
    with_runtime_path(&mut spec, ctx);
    spec.stderr = sandbox::Stdio::File(File::create(&stderr_path)?);
    spec.limits.watch_files.push(stderr_path.clone());

    if let Some(Ok(interactor)) = &tools.interactor {
        return run_interactive(ctx, worker, problem, tools, interactor, spec, full, case, &input, &answer);
    }

    let output = if problem.stdio {
        let out = run_dir.join(STDOUT_NAME);
        spec.stdin = sandbox::Stdio::File(File::open(&input)?);
        spec.stdout = sandbox::Stdio::File(File::create(&out)?);
        out
    } else {
        let dst = run_dir.join(problem.input_file());
        retry_io(|| std::fs::copy(&input, &dst)).with_context(|| format!("copying {}", case.input))?;
        run_dir.join(problem.output_file())
    };
    spec.limits.watch_files.push(output.clone());

    let r = worker.container().run(spec)?;
    anyhow::ensure!(sandbox::is_plain_dir(&run_dir), "contestant scratch directory changed unexpectedly");
    if std::env::var_os("OIJ_DEBUG").is_some() {
        eprintln!(
            "[w{}] run {}: {:?} wall {} ms cpu {} ms",
            worker.index(),
            case.input,
            r.outcome,
            r.wall_ms,
            r.cpu_ms
        );
    }
    let mut cr = CaseResult {
        input: case.input.clone(),
        verdict: Verdict::AC,
        ratio: 0.0,
        time_ms: r.cpu_ms,
        memory_kb: r.peak_memory_bytes / 1024,
        message: String::new(),
    };
    if let Some(v) = program_failure(&r) {
        cr.verdict = v;
        cr.message = failure_message(&r, &stderr_path);
        return Ok(cr);
    }
    if !sandbox::is_single_link_file(&output) {
        cr.verdict = Verdict::NoOutput;
        cr.message = format!("Output file {} not found", problem.output_file());
        return Ok(cr);
    }
    let (v, ratio, msg) = evaluate(ctx, worker, problem, tools, &input, &output, &answer, full)?;
    cr.verdict = v;
    cr.ratio = ratio;
    cr.message = msg;
    Ok(cr)
}

/// Let a dynamically linked program (built without `-static`, or a
/// prebuilt checker) find libstdc++-6.dll, libgcc_s_seh-1.dll,
/// libwinpthread-1.dll etc. in the compiler's folder.
fn with_runtime_path(spec: &mut sandbox::RunSpec, ctx: &JudgeContext) {
    if !ctx.tools.runtime_path.is_empty() {
        spec.env.push(("PATH".into(), ctx.tools.runtime_path.clone()));
    }
}

fn program_failure(r: &sandbox::RunResult) -> Option<Verdict> {
    use sandbox::Outcome::*;
    match r.outcome {
        Ok => None,
        TimeLimit | IdleLimit => Some(Verdict::TLE),
        MemoryLimit => Some(Verdict::MLE),
        OutputLimit => Some(Verdict::OLE),
        NonZeroExit | Crashed | ProcessLimit => Some(Verdict::RE),
    }
}

fn failure_message(r: &sandbox::RunResult, stderr: &Path) -> String {
    let mut m = r.describe();
    if matches!(r.outcome, sandbox::Outcome::NonZeroExit | sandbox::Outcome::Crashed) {
        let t = tail(stderr, 512);
        if !t.is_empty() {
            m.push_str("\n");
            m.push_str(&t);
        }
    }
    m
}

/// testlib interactor connected to the contestant through two pipes.
#[allow(clippy::too_many_arguments)]
fn run_interactive(
    ctx: &JudgeContext,
    worker: &Worker,
    problem: &Problem,
    tools: &ProblemTools,
    interactor: &Path,
    mut spec: sandbox::RunSpec,
    full: f64,
    case: &Case,
    input: &Path,
    answer: &Path,
) -> Result<CaseResult> {
    let check_dir = worker.check_dir();
    worker.clean_dir(&check_dir)?;
    let tout = check_dir.join("__oij_tout");
    let ierr = check_dir.join("__oij_interactor_stderr");

    let (to_contestant_r, to_contestant_w) = sandbox::pipe()?;
    let (to_interactor_r, to_interactor_w) = sandbox::pipe()?;
    spec.stdin = sandbox::Stdio::File(to_contestant_r);
    spec.stdout = sandbox::Stdio::File(to_interactor_w);

    let mut il = sandbox::Limits::program(ctx.settings.checker.cpu_ms, ctx.settings.checker.memory_mb << 20);
    il.wall_ms = spec.limits.wall_ms + 2000;
    il.output_bytes = 256 << 20;
    il.watch_files = vec![tout.clone(), ierr.clone()];
    let mut ispec = sandbox::RunSpec::new(interactor, &check_dir, il);
    with_runtime_path(&mut ispec, ctx);
    ispec.args = vec![input.into(), tout.clone().into(), answer.into()];
    ispec.stdin = sandbox::Stdio::File(to_interactor_r);
    ispec.stdout = sandbox::Stdio::File(to_contestant_w);
    ispec.stderr = sandbox::Stdio::File(File::create(&ierr)?);

    let stderr_path = worker.run_dir().join(STDERR_NAME);
    let ichild = sandbox::Container::unisolated().spawn(ispec)?;
    let cchild = match worker.container().spawn(spec) {
        Ok(c) => c,
        Err(e) => {
            ichild.kill();
            return Err(e.into());
        }
    };
    let (cr, ir) = std::thread::scope(|s| {
        let h = s.spawn(move || ichild.wait());
        let c = cchild.wait();
        (c, h.join().expect("interactor wait thread"))
    });
    anyhow::ensure!(sandbox::is_plain_dir(&worker.run_dir()), "contestant scratch directory changed unexpectedly");

    let mut res = CaseResult {
        input: case.input.clone(),
        verdict: Verdict::AC,
        ratio: 0.0,
        time_ms: cr.cpu_ms,
        memory_kb: cr.peak_memory_bytes / 1024,
        message: String::new(),
    };
    let interactor_ok = matches!(ir.outcome, sandbox::Outcome::Ok | sandbox::Outcome::NonZeroExit);
    let iv = interactor_ok.then(|| crate::checker::interpret_testlib(ir.exit_code, tail(&ierr, 4096)));
    // Whoever stopped first decides: an interactor that rejected the
    // dialogue (WA) is not masked by the contestant hanging afterwards, and a
    // contestant killed for TLE / RE is not masked by the interactor then
    // complaining about unexpected EOF.
    let interactor_first = ir.wall_ms + 20 < cr.wall_ms;

    let contestant_failed = program_failure(&cr);
    if let Some(iv) = &iv {
        if iv.verdict != Verdict::AC && (interactor_first || contestant_failed.is_none()) {
            res.verdict = iv.verdict;
            res.ratio = iv.ratio;
            res.message = iv.message.clone();
            return Ok(res);
        }
    }
    if let Some(v) = contestant_failed {
        res.verdict = v;
        res.message = failure_message(&cr, &stderr_path);
        return Ok(res);
    }
    let Some(iv) = iv else {
        res.verdict = Verdict::SystemError;
        res.message = format!("Interactor: {}", ir.describe());
        return Ok(res);
    };
    if tools.checker.is_some() {
        let (v, ratio, msg) = evaluate(ctx, worker, problem, tools, input, &tout, answer, full)?;
        res.verdict = v;
        res.ratio = ratio;
        res.message = msg;
    } else {
        res.ratio = iv.ratio;
        res.message = iv.message;
    }
    Ok(res)
}

fn answer_case(
    ctx: &JudgeContext,
    worker: &Worker,
    contestant: &str,
    problem: &Problem,
    tools: &ProblemTools,
    full: f64,
    case: &Case,
) -> Result<CaseResult> {
    let input = ctx.dir.data_file(&case.input);
    let answer = ctx.dir.data_file(&case.output);
    let name = answer_file_name(problem, case);
    let Some(output) = find_answer(ctx.dir, contestant, problem, &name) else {
        return Ok(case_result(case, Verdict::NoOutput, 0.0, format!("{name} not submitted")));
    };
    if !answer.is_file() {
        return Ok(case_result(case, Verdict::SystemError, 0.0, format!("Answer file not found: {}", case.output)));
    }
    let (v, ratio, msg) = evaluate(ctx, worker, problem, tools, &input, &output, &answer, full)?;
    Ok(case_result(case, v, ratio, msg))
}

fn is_multi_program(problem: &Problem) -> bool {
    problem.kind == ProblemKind::Communication && problem.communication.as_ref().is_some_and(|c| c.multi_program)
}

pub(crate) struct MultiRequest {
    grader: PathBuf,
    headers: Vec<(PathBuf, String, bool)>,
    sources: Vec<(String, Option<PathBuf>)>,
}

fn multi_request(dir: &ContestDir, contestant: &str, problem: &Problem) -> Result<MultiRequest, String> {
    let comm = problem.communication.as_ref().expect("multi-program configuration");
    let file_name = |p: &Path| p.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let stem = |p: &Path| p.file_stem().unwrap_or_default().to_string_lossy().into_owned();

    let mut grader: Option<PathBuf> = None;
    let mut headers: Vec<(PathBuf, String, bool)> = Vec::new();
    for i in &comm.interfaces {
        let p = dir.data_file(i);
        if !p.is_file() {
            return Err(format!("Interface file not found: {i}"));
        }
        if Lang::from_path(&p).is_some() && stem(&p).eq_ignore_ascii_case("grader") {
            grader = Some(p);
        } else {
            headers.push((p.clone(), file_name(&p), false));
        }
    }
    let Some(grader) = grader else {
        return Err("Multi-program communication needs a grader.cpp among the interface files".into());
    };
    if comm.sources.is_empty() {
        return Err("Communication problem has no source files configured".into());
    }

    let sources = comm.sources.iter().map(|n| (n.clone(), find_source(dir, contestant, problem, n))).collect();
    Ok(MultiRequest { grader, headers, sources })
}

/// Compile each communication program independently. Leases travel with
/// the queue item until its executables have been copied into the run directory.
fn prepare_multi(
    ctx: &JudgeContext,
    worker: &Worker,
    problem: &Problem,
    request: &MultiRequest,
    source_hash: &mut Option<String>,
) -> Result<Result<CompiledProgram, (Status, String)>> {
    let file_name = |p: &Path| p.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let stem = |p: &Path| p.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let mut hash = blake3::Hasher::new();
    let sources: Vec<_> = request
        .sources
        .iter()
        .map(|(_, path)| {
            path.as_ref().map(|path| {
                let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()));
                if let Ok(bytes) = &bytes {
                    hash_source(&mut hash, path, bytes);
                }
                (path, bytes)
            })
        })
        .collect();
    *source_hash = Some(if sources.iter().flatten().any(|(_, data)| data.is_ok()) {
        hash.finalize().to_hex()[..32].to_string()
    } else {
        String::new()
    });

    let compile =
        |main: &Path, bytes: Option<Vec<u8>>| -> Result<std::result::Result<(PathBuf, String, Lease), String>> {
            let lang = Lang::from_path(main).unwrap_or(Lang::Cpp);
            let Some((compiler, version)) = ctx.tools.get(lang) else {
                return Ok(Err(format!("No compiler configured for {lang:?}")));
            };
            let mut files = vec![(main.to_path_buf(), file_name(main), true)];
            files.extend(request.headers.iter().cloned());
            let req = BuildRequest {
                files,
                compiler: problem_compiler(problem, compiler),
                extra_args: problem.compile_args.clone(),
            };
            let inputs = req.read_inputs_with_first(bytes)?;
            Ok(match build_with_inputs(worker, &req, &inputs, version, &ctx.dir.build_cache(), &ctx.settings.build)? {
                BuildOutput::Ok { exe, log, lease, .. } => Ok((exe, log, lease)),
                BuildOutput::Failed { log } => Err(log),
            })
        };

    let mut programs = Vec::new();
    let mut logs = String::new();
    for ((name, _), source) in request.sources.iter().zip(sources) {
        if ctx.cancel.load(Ordering::Relaxed) {
            anyhow::bail!("Cancelled");
        }
        let Some((src, bytes)) = source else {
            return Ok(Err((Status::NoSource, format!("{name} not found"))));
        };
        match compile(src, Some(bytes?))? {
            Ok((exe, log, lease)) => {
                if !log.trim().is_empty() {
                    logs.push_str(&format!("[{}]\n{}\n", file_name(src), log.trim()));
                }
                programs.push((exe, format!("{}.exe", stem(src)), lease));
            }
            Err(log) => return Ok(Err((Status::CompileError, format!("[{}]\n{log}", file_name(src))))),
        }
    }
    let (grader_exe, grader_lease) = match compile(&request.grader, None)? {
        Ok((exe, _, lease)) => (exe, lease),
        Err(log) => return Ok(Err((Status::SystemError, format!("Grader failed to compile:\n{log}")))),
    };
    programs.push((grader_exe, "grader.exe".into(), grader_lease));
    Ok(Ok(CompiledProgram::Multi { programs, log: logs }))
}

/// Read access for one worker's sandbox to a cached executable, revoked on
/// drop. ACL updates of one file are read-modify-write, so they are
/// serialised (two workers may run the same cached program at once).
struct ExeGrant<'a> {
    worker: &'a Worker,
    exe: PathBuf,
}

use crate::workspace::EXE_ACL_LOCK;

impl<'a> ExeGrant<'a> {
    fn new(worker: &'a Worker, exe: &Path) -> Result<ExeGrant<'a>> {
        let _g = EXE_ACL_LOCK.lock();
        worker.container().grant_read(exe).with_context(|| format!("granting access to {}", exe.display()))?;
        Ok(ExeGrant { worker, exe: exe.to_path_buf() })
    }
}

impl Drop for ExeGrant<'_> {
    fn drop(&mut self) {
        let _g = EXE_ACL_LOCK.lock();
        let _ = self.worker.container().revoke(&self.exe);
    }
}

/// Only compile a task's program (OI contests with compile-check feedback).
/// `Judged` with score 0 means it compiled; `CompileError` carries the log.
pub fn compile_check(ctx: &JudgeContext, worker: &Worker, contestant: &str, problem: &Problem) -> ProblemResult {
    compile_check_prebuilt(ctx, worker, contestant, problem, None)
}

pub(crate) fn compile_check_prebuilt(
    ctx: &JudgeContext,
    worker: &Worker,
    contestant: &str,
    problem: &Problem,
    prepared: Option<Prebuilt>,
) -> ProblemResult {
    let full = problem.full_score();
    let out = |status, msg: String| ProblemResult::empty(contestant, &problem.name, full, status, msg);
    if problem.kind == ProblemKind::Answer {
        return out(Status::Judged, String::new());
    }
    match prepared.or_else(|| prebuild(ctx, worker, contestant, problem)).map(|p| p.program) {
        Some(Ok(CompiledProgram::Single { log, .. })) => out(Status::Judged, log.trim().to_string()),
        Some(Ok(CompiledProgram::Multi { log, .. })) => out(Status::Judged, log),
        Some(Err((status, msg))) => out(status, msg),
        None => out(Status::SystemError, "Cancelled".into()),
    }
}
