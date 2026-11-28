//! End-to-end: judge examples/demo-contest and compare with expected.json.
#![cfg(windows)]

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;

use judge_core::{source_fingerprint, AppSettings, Event, Status};
use oij::project::ExportFormat;
use oij::project::{Project, Selection};

#[test]
fn demo_contest_scores() {
    sandbox::init_process();
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/demo-contest");
    // Work on a copy so the test never touches the checked-in example.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("demo");
    copy_dir(&src, &root);
    let _ = std::fs::remove_dir_all(root.join(".oij"));

    let project = Project::open(&root).unwrap();
    let mut settings = AppSettings::default();
    settings.workers = 4;
    let cancel = AtomicBool::new(false);
    let n = project.judge(&settings, &Selection::default(), &|_| {}, &cancel).unwrap();
    assert_eq!(n, 35);

    let expected: HashMap<String, HashMap<String, f64>> =
        serde_json::from_str(&std::fs::read_to_string(root.join("expected.json")).unwrap()).unwrap();
    let mut errors = Vec::new();
    for s in project.summaries().unwrap() {
        let want = expected[&s.contestant][&s.problem];
        if (s.score - want).abs() > 1e-9 {
            errors.push(format!("{}/{}: got {} ({}), want {want}", s.contestant, s.problem, s.score, s.label));
        }
    }
    assert!(errors.is_empty(), "{}", errors.join("\n"));

    // Nothing is stale right after judging.
    let engine = project.engine(&settings);
    let stale = project.tasks(&engine, &Selection { only_stale: true, ..Default::default() }).unwrap();
    assert!(stale.is_empty(), "{stale:?}");

    // Editing a source makes exactly that task stale.
    let f = root.join("source/bob/sum.cpp");
    let text = r#"#include <cstdio>
int main() { long long a, b; scanf("%lld%lld", &a, &b); printf("%lld\n", a + b); }
"#;
    std::fs::write(&f, text).unwrap();
    let stale = project.tasks(&engine, &Selection { only_stale: true, ..Default::default() }).unwrap();
    assert_eq!(stale.len(), 1);
    project.judge(&settings, &Selection { only_stale: true, ..Default::default() }, &|_| {}, &cancel).unwrap();
    let r = project.result("bob", "sum").unwrap().unwrap();
    assert_eq!(r.score, 100.0, "{r:#?}");
}

#[test]
fn judging_uses_the_source_snapshot_prepared_before_start() {
    sandbox::init_process();
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    std::fs::create_dir_all(root.join("source/team")).unwrap();
    std::fs::create_dir_all(root.join("data")).unwrap();
    std::fs::write(
        root.join("contest.toml"),
        r#"
[[problem]]
name = "p"
stdio = true
[[problem.subtask]]
score = 100
time_ms = 1000
memory_mb = 256
cases = [{input = "in", output = "out"}]
"#,
    )
    .unwrap();
    std::fs::write(root.join("data/in"), "").unwrap();
    std::fs::write(root.join("data/out"), "42\n").unwrap();
    let source = root.join("source/team/p.cpp");
    std::fs::write(&source, "#include <cstdio>\nint main() { puts(\"42\"); }").unwrap();
    let project = Project::open(root).unwrap();
    let p = &project.contest.problems[0];
    let original = source_fingerprint(&project.dir, "team", p);
    let settings = AppSettings { workers: 1, overlap_compile: false, ..Default::default() };
    let cancel = AtomicBool::new(false);
    project
        .judge(
            &settings,
            &Selection::default(),
            &|event| {
                if matches!(event, Event::Started { .. }) {
                    std::fs::write(&source, "#error edited after compilation").unwrap();
                }
            },
            &cancel,
        )
        .unwrap();
    let r = project.result("team", "p").unwrap().unwrap();
    assert_eq!((r.score, r.source_hash), (100.0, original));
    let edited = source_fingerprint(&project.dir, "team", p);
    for _ in 0..2 {
        project.judge(&settings, &Selection::default(), &|_| {}, &cancel).unwrap();
        let r = project.result("team", "p").unwrap().unwrap();
        assert_eq!((r.status, r.source_hash), (Status::CompileError, edited.clone()));
        assert!(r.message.contains("edited after compilation"));
    }
    project
        .judge(
            &settings,
            &Selection::default(),
            &|event| {
                if matches!(event, Event::Started { .. }) {
                    cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                assert!(event.result().is_none());
            },
            &cancel,
        )
        .unwrap();
}

#[test]
fn summary_csv_matches_detail_csv_in_both_languages() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    for name in ["team2", "team10", "comma,name", "missing"] {
        std::fs::create_dir_all(root.join("source").join(name)).unwrap();
    }
    std::fs::write(root.join("contest.toml"), "title = 'T'\n[[problem]]\nname = 'p'\ntitle = 'A,\"B\"'\n").unwrap();
    let project = Project::open(root).unwrap();
    let mut results = Vec::new();
    for (name, status, score, time) in [
        ("team2", Status::Judged, 20.25, 10),
        ("team10", Status::Judged, 20.25, 20),
        ("comma,name", Status::CompileError, 0.0, 0),
    ] {
        let mut r = judge_core::ProblemResult::empty(name, "p", 100.0, status, "");
        r.score = score;
        r.time_ms = time;
        results.push(r);
    }
    project.store.lock().save_many(&results).unwrap();
    let stats = project.stats().unwrap();
    for code in ["en", "zh-CN"] {
        let path = root.join("scores.csv");
        project.export(ExportFormat::Csv, &path, code).unwrap();
        let bytes = std::fs::read(path).unwrap();
        assert!(bytes.starts_with(&[0xef, 0xbb, 0xbf]));
        let old = export::to_csv(&export::ExportData {
            contest: &project.contest,
            contestants: &project.contestants,
            results: &results,
            stats: &stats,
            lang: export::Lang::from_code(code),
        });
        assert_eq!(bytes, old.as_bytes());
    }
}

fn copy_dir(from: &std::path::Path, to: &std::path::Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let p = e.path();
        if e.file_type().unwrap().is_dir() {
            copy_dir(&p, &to.join(e.file_name()));
        } else {
            std::fs::copy(&p, to.join(e.file_name())).unwrap();
        }
    }
}
