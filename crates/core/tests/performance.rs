mod support;

use std::time::{Duration, Instant};

use support::{parse_json, run_hashline, tmpfile};

const PERF_ENV: &str = "HASHLINE_RUN_PERF";
const RUNS: usize = 5;

#[test]
fn hash_read_json_10k_lines_stays_within_envelope() {
    if std::env::var_os(PERF_ENV).is_none() {
        eprintln!("skipping performance test; set {PERF_ENV}=1 to enable");
        return;
    }

    let file = tmpfile(&generate_fixture(10_000));
    let file_arg = file.to_string_lossy().into_owned();
    let best = best_duration(|| {
        let (_stdout, stderr, code) = run_hashline(&["read", &file_arg, "--json"]);
        assert_eq!(code, 0, "expected success, got stderr: {stderr}");
    });

    eprintln!("PERF read_json_10k best-of-{RUNS} = {best:?} (envelope 80ms)");
    assert!(
        best <= Duration::from_millis(80),
        "expected read --json best-of-{RUNS} to stay under 80ms, got {:?}",
        best
    );
}

#[test]
fn stats_json_10k_lines_stays_within_envelope() {
    if std::env::var_os(PERF_ENV).is_none() {
        eprintln!("skipping performance test; set {PERF_ENV}=1 to enable");
        return;
    }

    let file = tmpfile(&generate_fixture(10_000));
    let file_arg = file.to_string_lossy().into_owned();
    let best = best_duration(|| {
        let parsed = parse_json(&["stats", &file_arg, "--json"]);
        assert_eq!(parsed["line_count"], 10_000);
    });

    eprintln!("PERF stats_json_10k best-of-{RUNS} = {best:?} (envelope 120ms)");
    assert!(
        best <= Duration::from_millis(120),
        "expected stats --json best-of-{RUNS} to stay under 120ms, got {:?}",
        best
    );
}

#[test]
fn verify_json_100_anchors_stays_within_envelope() {
    if std::env::var_os(PERF_ENV).is_none() {
        eprintln!("skipping performance test; set {PERF_ENV}=1 to enable");
        return;
    }

    let file = tmpfile(&generate_fixture(10_000));
    let file_arg = file.to_string_lossy().into_owned();
    let read = parse_json(&["read", &file_arg, "--json"]);
    let anchor_values = read["lines"]
        .as_array()
        .expect("read lines array")
        .iter()
        .take(100)
        .map(|line| {
            format!(
                "{}:{}",
                line["n"].as_u64().unwrap(),
                line["hash"].as_str().unwrap()
            )
        })
        .collect::<Vec<_>>();
    let anchor_refs = anchor_values
        .iter()
        .map(|value| value.as_str())
        .collect::<Vec<_>>();

    let best = best_duration(|| {
        let mut args = vec!["verify", file_arg.as_str()];
        args.extend(anchor_refs.iter().copied());
        let (stdout, stderr, code) = run_hashline(&args);
        assert_eq!(
            code, 0,
            "expected success, got stderr: {stderr}, stdout: {stdout}"
        );
    });

    eprintln!("PERF verify_100_anchors_10k best-of-{RUNS} = {best:?} (envelope 120ms)");
    assert!(
        best <= Duration::from_millis(120),
        "expected verify 100 anchors best-of-{RUNS} to stay under 120ms, got {:?}",
        best
    );
}

#[test]
fn patch_swap_1_line_100k_lines_stays_within_envelope() {
    if std::env::var_os(PERF_ENV).is_none() {
        eprintln!("skipping performance test; set {PERF_ENV}=1 to enable");
        return;
    }

    // One-line SWAP on a 100k-line file: the headline #132 metric (the
    // 2026-11-09 baseline measured ~111ms on Windows for this shape).
    // The fixture is restored before every timed run, outside the timed
    // window, so each run patches the same content.
    let fixture = generate_fixture(100_000);
    let file = tmpfile(&fixture);
    let file_arg = file.to_string_lossy().into_owned();
    let mut best = Duration::MAX;
    for _ in 0..RUNS {
        std::fs::write(&file, &fixture).expect("restore fixture");
        let start = Instant::now();
        let (stdout, stderr, code) = run_hashline(&[
            "patch",
            &file_arg,
            "SWAP 50000:\n+fn patched_line_50000() {}",
        ]);
        assert_eq!(
            code, 0,
            "expected success, got stderr: {stderr}, stdout: {stdout}"
        );
        best = best.min(start.elapsed());
    }

    eprintln!("PERF patch_swap_1_line_100k best-of-{RUNS} = {best:?} (envelope 300ms)");
    assert!(
        best <= Duration::from_millis(300),
        "expected patch SWAP 1 line on 100k best-of-{RUNS} to stay under 300ms, got {:?}",
        best
    );
}

/// Reference measurement, not an envelope: the same 1-line replacement
/// on the same 100k-line fixture, done by `sed -i`, timed the same way
/// (best-of-5 of the full process invocation, fixture restored before
/// each run). Lets the benchmark doc compare hashline and sed on the
/// same runner, same file, same statistic instead of the November
/// numbers from a different machine. Unix-only: `sed` is a POSIX tool
/// and the perf job runs on ubuntu. No envelope: this is a reference,
/// not a gate — if sed is faster, the number just shows it.
#[test]
#[cfg(unix)]
fn sed_replace_1_line_100k_lines_reference() {
    if std::env::var_os(PERF_ENV).is_none() {
        eprintln!("skipping performance test; set {PERF_ENV}=1 to enable");
        return;
    }

    let fixture = generate_fixture(100_000);
    let file = tmpfile(&fixture);
    let file_arg = file.to_string_lossy().into_owned();
    let mut best = Duration::MAX;
    for _ in 0..RUNS {
        std::fs::write(&file, &fixture).expect("restore fixture");
        let start = Instant::now();
        let status = std::process::Command::new("sed")
            .args([
                "-i",
                "50000s/.*/fn patched_line_50000() {}/",
                file_arg.as_str(),
            ])
            .status()
            .expect("run sed");
        assert!(status.success(), "expected sed to succeed");
        best = best.min(start.elapsed());
    }

    // Prove sed made the same edit hashline's SWAP makes (outside the
    // timed window; the file is still in its post-sed state).
    let content = std::fs::read_to_string(&file).expect("read patched file");
    assert_eq!(
        content.lines().nth(49_999).expect("line 50000"),
        "fn patched_line_50000() {}",
        "sed should have replaced line 50000"
    );

    eprintln!("PERF sed_replace_1_line_100k best-of-{RUNS} = {best:?} (reference, no envelope)");
}

fn best_duration(mut f: impl FnMut()) -> Duration {
    let mut best = Duration::MAX;
    for _ in 0..RUNS {
        let start = Instant::now();
        f();
        best = best.min(start.elapsed());
    }
    best
}

fn generate_fixture(line_count: usize) -> String {
    let mut lines = Vec::with_capacity(line_count);
    for i in 0..line_count {
        lines.push(format!(
            "fn generated_line_{i:05}() {{ let value = \"{:08x}\"; }}",
            i.wrapping_mul(2654435761_u32 as usize)
        ));
    }
    lines.join("\n") + "\n"
}
