//! End-to-end smoke tests driving the built `ccc` binary — the only checks that exercise
//! argument validation, exit codes, and the rendered frame as a user would see them.

use std::process::Command;

fn ccc() -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_ccc"));
    // Hermetic: point XDG at a nonexistent dir so a developer's real ~/.config/ccc/ccc.conf
    // can never leak into smoke assertions (the fleet frames changed everything once the
    // owner's config defined nine live stations).
    c.env("XDG_CONFIG_HOME", "/does-not-exist-ccc-tests");
    c
}

#[test]
fn once_lands_on_the_overview_tab() {
    // Owner directive 2026-10-11: plain `ccc` opens the consolidated Overview tab —
    // the fleet chips with a disk column — NOT every station's detail panels.
    let out = ccc().args(["--once", "--station", "workbox", "--width", "120", "--height", "36", "--no-color"]).output().expect("run");
    assert!(out.status.success(), "exit {}", out.status);
    let text = String::from_utf8_lossy(&out.stdout);
    // Tab bar pads numbers inside brackets, so probe on the inner label; chips print as "[2] <label>".
    for probe in ["COMMAND CONTROL", "1 overview", "[2] workbox", "STATION", "cpu", "disk"] {
        assert!(text.contains(probe), "overview frame missing {probe:?}: {text}");
    }
    // Overview aggregates TOP PROCS fleet-wide (owner 2026-10-11) but renders NO per-station
    // detail panels ("… cores · util …" belongs to the station tabs; scoping bug fixed there).
    assert!(text.contains("TOP PROCS"), "overview carries the aggregate process table: {text}");
    assert!(!text.contains("cores · util"), "per-station CPU detail must stay off the overview: {text}");
}

#[test]
fn once_renders_a_frame_with_sections() {
    // --focus by name drills into a station tab where the detail panels live. With the
    // default summary mode the local station sits at tab 2 (tab 1 is overview).
    let out = ccc()
        .args(["--once", "--station", "workbox", "--focus", "workbox", "--width", "96", "--height", "36", "--no-color"])
        .output()
        .expect("run");
    assert!(out.status.success(), "exit {}", out.status);
    let text = String::from_utf8_lossy(&out.stdout);
    for probe in ["COMMAND CONTROL", "CPU ", "MEM ", "NVRAM", "DISK ", "TOP PROCS"] {
        assert!(text.contains(probe), "frame missing {probe:?}: {text}");
    }
    // Footer reports whichever end of the status line applies to THIS machine; both are valid.
    assert!(
        text.contains("ALL STATIONS NOMINAL") || text.contains("ACTIVE ALERTS"),
        "footer missing status summary: {text}"
    );
}

#[test]
fn rejects_nan_interval_and_out_of_range_thresholds() {
    // Review fix #14: NaN used to pass validation and panic inside Duration::from_secs_f64.
    let out = ccc().args(["--interval", "NaN", "--once"]).output().expect("run");
    assert_eq!(out.status.code(), Some(2), "NaN interval must be an argument error");
    let err = String::from_utf8_lossy(&out.stderr);
    // Wording dropped the literal `--` prefix when settings gained config-file sources;
    // the invariant tested here is exit 2 with a named complaint, not the dash.
    assert!(err.contains("interval"), "message: {err}");

    let out = ccc().args(["--warn", "nan", "--once"]).output().expect("run");
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("warn"), "message: {}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn rejects_unquoted_malformed_host_spec() {
    // `-p` with no value: ssh token parsing must fail fast with a helpful message.
    let out = ccc().args(["-H", "box=-p", "--once"]).output().expect("run");
    assert_eq!(out.status.code(), Some(2));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("missing value"), "message: {err}");
}

#[test]
fn version_flag_works() {
    let out = ccc().arg("--version").output().expect("run");
    assert!(out.status.success());
    let v = String::from_utf8_lossy(&out.stdout);
    assert!(v.contains("ccc"), "stdout: {v}");
}

#[test]
fn config_file_defines_named_stations_and_focus() {
    let dir = std::env::temp_dir().join(format!("ccc-cfg-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("tmpdir");
    let path = dir.join("lab.conf");
    std::fs::write(&path, "local fedora\nk8s default homelab\nfocus fedora\n").expect("write conf");
    let out = ccc()
        .args(["--config", path.to_str().unwrap(), "--once", "--width", "96", "--height", "36", "--no-color"])
        .output()
        .expect("run");
    assert!(out.status.success(), "exit {}\nstderr: {}", out.status, String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8_lossy(&out.stdout);
    // focus=fedora => local tab renders its CPU section under label fedora;
    // K8S:homelab appears as a tab in the strip even where kubectl is absent (STALE).
    assert!(text.contains("fedora"), "tab/local label missing: {text}");
    assert!(text.contains("K8S:homelab"), "fleet tab label missing: {text}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn explicit_missing_config_is_fatal() {
    // A typo'd --config path must fail loudly, not silently run with zero stations.
    let out = ccc().args(["--config", "/nonexistent-dir/ccc.conf", "--once"]).output().expect("run");
    assert_eq!(out.status.code(), Some(2), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stderr).contains("/nonexistent-dir/ccc.conf"));
}

#[test]
fn station_flags_replace_config_stations() {
    let dir = std::env::temp_dir().join(format!("ccc-cfg-rep-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("tmpdir");
    let path = dir.join("lab.conf");
    std::fs::write(&path, "ssh ghostbox ghost.invalid\n").expect("write conf");
    let out = ccc()
        .args(["--config", path.to_str().unwrap(), "-H", "visible=example.invalid", "--once", "--width", "96", "--height", "30", "--no-color"])
        .output()
        .expect("run");
    assert!(out.status.success(), "exit {}\nstderr: {}", out.status, String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8_lossy(&out.stdout);
    // CLI wins wholesale: the file's station must NOT appear; the -H label must.
    assert!(!text.contains("ghostbox"), "config station leaked past CLI override: {text}");
    assert!(text.contains("visible"), "CLI station label missing: {text}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn llm_router_flag_validates_and_opens_its_tab() {
    // A router URL must be http(s), and a named key file must exist: both fail before the UI.
    let out = ccc().args(["--llm", "spark=ftp://llm.example", "--once"]).output().expect("run");
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("http://"), "{}", String::from_utf8_lossy(&out.stderr));
    let out = ccc().args(["--llm", "spark=https://llm.example /nonexistent-ccc/key", "--once"]).output().expect("run");
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("key file"), "{}", String::from_utf8_lossy(&out.stderr));
    let out = ccc().args(["--llm", "spark=https://user:pw@llm.example", "--once"]).output().expect("run");
    assert_eq!(out.status.code(), Some(2), "credentials in a URL are refused");
    assert!(!String::from_utf8_lossy(&out.stderr).contains("pw@"), "and never echoed: {}", String::from_utf8_lossy(&out.stderr));

    // An unreachable router still gets its tab, opened by default, with the failure on it.
    let out = ccc()
        .args(["--llm", "spark=http://127.0.0.1:9", "--once", "--width", "120", "--height", "30", "--no-color"])
        .output()
        .expect("run");
    assert!(out.status.success(), "exit {}\nstderr: {}", out.status, String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("[ 3 LLM:spark ]"), "the router tab is focused: {text}");
    assert!(text.contains("llm router: telemetry:"), "the failure is shown, not a blank tab: {text}");
}

#[test]
fn no_config_ignores_the_default_config_file() {
    // --no-config must skip the default file entirely: its stations, its settings, and any line
    // this build cannot parse (a newer directive must not lock an older binary out of a flag run).
    // The temp dir is removed when its guard drops, even if an assertion fails.
    let dir = tempfile::tempdir().expect("tmpdir");
    std::fs::create_dir_all(dir.path().join("ccc")).expect("ccc dir");
    let conf = dir.path().join("ccc").join("ccc.conf");
    // A label no machine is likely to carry, so its absence can only mean the file was skipped.
    let label = "cfgonly-zq7x";
    let run = |args: &[&str]| {
        let out = ccc()
            .env("XDG_CONFIG_HOME", dir.path())
            .args(args)
            .args(["--once", "--width", "120", "--height", "30", "--no-color"])
            .output()
            .expect("run");
        (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
    };

    std::fs::write(&conf, format!("local {label}\n")).expect("write config");
    let (code, frame, err) = run(&[]);
    assert_eq!(code, Some(0), "stderr: {err}");
    assert!(frame.contains(&format!("[2] {label}")), "control: the default file names the station: {frame}");
    let (code, frame, err) = run(&["--no-config"]);
    assert_eq!(code, Some(0), "stderr: {err}");
    // A real frame with one station on it, and that station is not the file's.
    for probe in ["COMMAND CONTROL", "1 overview", "1 STATION AGGREGATED", "[2] "] {
        assert!(frame.contains(probe), "--no-config frame missing {probe:?}: {frame}");
    }
    assert!(!frame.contains(label), "--no-config still read the default file: {frame}");

    std::fs::write(&conf, format!("local {label}\nfuture-directive 1\n")).expect("write config");
    assert_eq!(run(&[]).0, Some(2), "control: an unknown directive in the default file is fatal");
    let (code, frame, err) = run(&["--no-config"]);
    assert_eq!(code, Some(0), "--no-config must not parse the file: {err}");
    assert!(frame.contains("1 STATION AGGREGATED"), "{frame}");
}
