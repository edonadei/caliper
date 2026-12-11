//! Offline smoke fixture lifecycle tests (ports Python `tests/test_smoke_fixtures.py`).
//!
//! Exercises all `tests/*-smoke.eval.yaml` specs, their workdir isolation,
//! stdio MCP fixture, and HTTP header-auth MCP fixture without spawning agent CLIs.

use std::fs;
#[cfg(unix)]
use std::net::TcpListener;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Command;
#[cfg(unix)]
use std::time::Duration;

use caliper_core::load_spec;
use caliper_runtime::workdir::AttemptWorkdir;
use tempfile::TempDir;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repo root must exist")
}

fn tests_dir() -> PathBuf {
    repo_root().join("tests")
}

fn collect_eval_yamls(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            collect_eval_yamls(&path, out);
        } else if path
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|n| n.ends_with(".eval.yaml"))
        {
            out.push(path);
        }
    }
}

#[test]
fn repo_specs_do_not_write_to_shared_tmp_paths() {
    let root = repo_root();
    let mut paths = Vec::new();
    for dir in ["examples", "skills", "tests"] {
        collect_eval_yamls(&root.join(dir), &mut paths);
    }
    assert!(!paths.is_empty(), "expected repo .eval.yaml specs");
    for path in paths {
        let spec = load_spec(&path).unwrap_or_else(|e| panic!("failed loading {:?}: {e}", path));
        for server in spec.mcp.values() {
            assert!(
                !server.args.iter().any(|arg| arg.starts_with("/tmp/")),
                "shared /tmp/ arg in {:?}",
                path
            );
        }
        for task in &spec.tasks {
            for text in [
                task.setup.as_deref(),
                task.cleanup.as_deref(),
                Some(task.prompt.as_str()),
                task.assert_script.as_deref(),
            ]
            .into_iter()
            .flatten()
            {
                assert!(
                    !text.contains("/tmp/"),
                    "shared /tmp/ path in {:?}: {}",
                    path,
                    task.name
                );
            }
        }
    }
}

#[test]
fn every_smoke_eval_pins_isolation() {
    let dir = tests_dir();
    let mut smoke_specs: Vec<PathBuf> = fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.ends_with("-smoke.eval.yaml"))
        })
        .collect();
    smoke_specs.sort();
    assert!(
        smoke_specs.len() >= 10,
        "expected at least 10 smoke specs, found {}",
        smoke_specs.len()
    );
    for path in smoke_specs {
        let spec = load_spec(&path).unwrap_or_else(|e| panic!("failed loading {:?}: {e}", path));
        assert_eq!(
            spec.user_customizations,
            Some(false),
            "{:?} must pin user_customizations: false",
            path
        );
    }
}

#[test]
fn backend_smoke_requires_a_fresh_artifact() {
    let spec_dir = tests_dir();
    let cases = [
        ("claude-code", "caliper-e2e-smoke.txt"),
        ("codex", "caliper-e2e-smoke-codex.txt"),
        ("hermes", "caliper-e2e-smoke-hermes.txt"),
        ("pi", "caliper-e2e-smoke-pi.txt"),
        ("antigravity", "caliper-e2e-smoke-antigravity.txt"),
        ("opencode", "caliper-e2e-smoke-opencode.txt"),
    ];

    let caller_dir = TempDir::new().unwrap();
    for (backend, artifact) in cases {
        let spec = load_spec(&spec_dir.join(format!("{backend}-smoke.eval.yaml"))).unwrap();
        let task = &spec.tasks[0];
        let assert_script = task
            .assert_script
            .as_deref()
            .expect("backend smoke task must have assert script");

        // Leftover file in caller dir must never leak into fresh attempt workdirs.
        let caller_file = caller_dir.path().join(artifact);
        fs::write(&caller_file, "hello").unwrap();

        let (output_path, sibling_path) = {
            let first = AttemptWorkdir::new(&spec_dir);
            first.enter().unwrap();
            let second = AttemptWorkdir::new(&spec_dir);
            second.enter().unwrap();

            for wd in [&first, &second] {
                assert!(
                    fs::read_dir(wd.path()).unwrap().next().is_none(),
                    "fresh workdir must be empty"
                );
                assert!(task.setup.is_none());
                assert!(task.cleanup.is_none());
                let missing = wd.run_python("assert", assert_script).unwrap();
                assert!(!missing.ok());
                assert!(
                    missing.output.contains("file was not created"),
                    "unexpected output: {}",
                    missing.output
                );
            }

            let output = first.path().join(artifact);
            fs::write(&output, "hello").unwrap();
            assert!(first.run_python("assert", assert_script).unwrap().ok());
            assert!(!second.run_python("assert", assert_script).unwrap().ok());

            (output, second.path())
        };

        assert!(!output_path.exists());
        assert!(!sibling_path.exists());
        assert_eq!(fs::read_to_string(&caller_file).unwrap(), "hello");
    }
}

#[test]
fn stdio_smoke_fixture_is_available_to_every_task() {
    let spec_dir = tests_dir();
    let spec = load_spec(&spec_dir.join("mcp-smoke.eval.yaml")).unwrap();
    let server = spec.mcp.get("echo").expect("echo server declared");
    assert!(
        server.args[0].starts_with("./"),
        "relative MCP arg must start with ./"
    );
    let script = spec_dir.join(&server.args[0]).canonicalize().unwrap();
    let request =
        r#"{"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "secret_word"}}"#;
    let code = format!(
        "import json, subprocess, sys\n\
         reply = subprocess.run([sys.executable, {script:?}], input={inp:?}, text=True, capture_output=True, check=True)\n\
         assert json.loads(reply.stdout)['result']['content'][0]['text'] == 'caliper'\n",
        script = script.to_string_lossy(),
        inp = format!("{request}\n"),
    );

    for task in &spec.tasks {
        let wd = AttemptWorkdir::new(&spec_dir);
        wd.enter().unwrap();
        assert!(task.setup.is_none());
        assert!(task.cleanup.is_none());
        let step = wd.run_python("assert", &code).unwrap();
        assert!(step.ok(), "{}", step.output);
        assert!(fs::read_dir(wd.path()).unwrap().next().is_none());
    }
}

#[cfg(unix)]
#[test]
fn http_smoke_keeps_pid_and_log_in_its_workdir() {
    let spec_dir = tests_dir();
    let spec = load_spec(&spec_dir.join("mcp-header-smoke.eval.yaml")).unwrap();
    let task = &spec.tasks[0];
    let setup_raw = task.setup.as_deref().expect("setup hook");
    let cleanup_cmd = task.cleanup.as_deref().expect("cleanup hook");

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);

    let wd = AttemptWorkdir::new(&spec_dir);
    wd.enter().unwrap();
    let home = wd.home().to_path_buf();
    let work_path = wd.path();

    // Exercise the real HTTP fixture entry point with reverse DNS forbidden.
    let launcher = home.join("http-launcher.py");
    fs::write(
        &launcher,
        concat!(
            "import runpy, socket, sys\n",
            "def no_reverse_dns(*args):\n",
            "    raise AssertionError('HTTP fixture must not resolve hostnames')\n",
            "socket.getfqdn = no_reverse_dns\n",
            "fixture = sys.argv.pop(1)\n",
            "runpy.run_path(fixture, run_name='__main__')\n",
        ),
    )
    .unwrap();

    let setup_cmd = format!(
        "export MCP_ECHO_TOKEN=fixture-test-token; {}",
        setup_raw
            .replace("8765", &port.to_string())
            .replace("python3", &format!("python3 \"{}\"", launcher.display()))
    );
    let pid_file = work_path.join("caliper-echo-http.pid");
    let log_file = work_path.join("caliper-echo-http.log");

    let step = wd.run_shell("setup", &setup_cmd).unwrap();
    let log_text = fs::read_to_string(&log_file).unwrap_or_default();
    assert!(step.ok(), "setup failed: {} | log: {log_text}", step.output);
    assert!(pid_file.exists(), "pid file missing");
    assert!(log_file.exists(), "log file missing");
    let pid: i32 = fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let alive_after_setup = Command::new("kill")
        .args(["-0", &pid.to_string()])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    assert!(
        alive_after_setup,
        "HTTP echo server PID {pid} not running after setup! log:\n{log_text}"
    );

    let url = format!("http://127.0.0.1:{port}/mcp");
    let payload = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {"name": "secret_word"}
    });

    // Unauthorized request must fail with 401 (use GET so the server's early 401
    // response never races against an unread POST body on loopback TCP).
    let unauth = ureq::get(&url).timeout(Duration::from_secs(5)).call();
    match unauth {
        Err(ureq::Error::Status(401, _)) => {}
        other => panic!("expected 401 unauthorized, got {other:?}"),
    }

    // Authorized request must return "caliper".
    let authed: serde_json::Value = ureq::post(&url)
        .timeout(Duration::from_secs(5))
        .set("Authorization", "Bearer fixture-test-token")
        .send_json(payload)
        .expect("authorized call should succeed")
        .into_json()
        .unwrap();
    assert_eq!(authed["result"]["content"][0]["text"], "caliper");

    let cleanup = wd.run_shell("cleanup", cleanup_cmd).unwrap();
    assert!(cleanup.ok(), "cleanup failed: {}", cleanup.output);

    // Wait briefly for process exit; ensure no stray server stays running.
    for _ in 0..50 {
        let alive = Command::new("kill")
            .args(["-0", &pid.to_string()])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !alive {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let alive = Command::new("kill")
        .args(["-0", &pid.to_string()])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    assert!(!alive, "HTTP echo server PID {pid} survived cleanup");

    drop(wd);
    assert!(!pid_file.exists());
    assert!(!log_file.exists());
}
