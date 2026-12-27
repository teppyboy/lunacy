//! Exercise polling, the webhook command, deployment and restart against a local GitHub API.
mod common;

use lunacy::{
    config::Config,
    daemon::{Command, Daemon},
    model::{list_runs, RunStatus},
};
use serde_json::json;
use std::{
    io::{Cursor, Write},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

#[test]
fn poll_and_webhook_deploy_exact_artifact_once_across_restart() {
    exercise(false);
}

#[test]
fn rerun_during_download_blocks_deploy() {
    exercise(true);
}

fn exercise(rerun: bool) {
    let fx = common::Fixture::new();
    let sha = fx.commit("README", "demo", "first");
    let state = tempfile::tempdir().unwrap();
    let api = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let addr = api.server_addr();
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    zip.start_file("index.html", zip::write::SimpleFileOptions::default())
        .unwrap();
    zip.write_all(b"hello").unwrap();
    let archive = zip.finish().unwrap().into_inner();
    let mut run = json!({"id":42,"workflow_id":7,"head_sha":sha,"head_branch":"master","event":"push","status":"completed","conclusion":"success","run_attempt":1,"path":".github/workflows/build.yml","repository":{"id":1,"full_name":"org/demo"},"head_repository":{"id":1,"full_name":"org/demo"}});
    run["created_at"] = json!("2026-12-27T17:20:11Z");
    run["head_commit"] = json!({"message":"first\nmore"});
    let completed = Arc::new(AtomicBool::new(false));
    let release = completed.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let done = stop.clone();
    let server = std::thread::spawn(move || {
        while !done.load(Ordering::Relaxed) {
            let Some(req) = api.recv_timeout(Duration::from_millis(50)).unwrap() else {
                continue;
            };
            if !release.load(Ordering::SeqCst) {
                run["status"] = json!("in_progress");
                run["conclusion"] = json!(null);
            } else {
                run["status"] = json!("completed");
                run["conclusion"] = json!("success");
            }
            let path = req.url().split('?').next().unwrap();
            let body = match path {
                "/repos/org/demo/branches/master" => json!({"commit":{"sha":sha}}),
                "/repos/org/demo/actions/workflows/build.yml/runs" => {
                    json!({"workflow_runs":[run]})
                }
                "/repos/org/demo/actions/runs/42" => run.clone(),
                "/repos/org/demo/actions/runs/42/artifacts" => {
                    json!({"total_count":2,"artifacts":[{"id":13,"name":"other"},{"id":17,"name":"dist","expired":false,"size_in_bytes":archive.len(),"workflow_run":{"id":42,"head_sha":sha}}]})
                }
                "/repos/org/demo/actions/artifacts/17/zip" => {
                    if rerun {
                        run["run_attempt"] = json!(2);
                    }
                    req.respond(tiny_http::Response::from_data(archive.clone()))
                        .unwrap();
                    continue;
                }
                p if p.starts_with("/repos/org/demo/statuses/") => json!({}),
                _ => panic!("unexpected request: {path}"),
            };
            req.respond(tiny_http::Response::from_string(body.to_string()))
                .unwrap();
        }
    });
    let path = state.path().join("config.toml");
    std::fs::write(&path, format!(r#"
[general]
state_dir='{}'
trigger_mode='both'
[github]
api_url='http://{addr}'
token='local-test'
webhook_secret='local-secret'
[[project]]
name='demo'
repo_path='{}'
checkout='none'
github_repo='org/demo'
shell=['bash','-c']
[project.github_actions]
workflow='build.yml'
artifacts=['dist']
deploy_refs=['master']
[[project.deploy]]
name='publish'
run='test "$LUNACY_CI_DIR" = "$LUNACY_ARTIFACT_DIR" && cat "$LUNACY_ARTIFACT_DIR/dist/index.html" >> deployed'
"#,state.path().display(),fx.work.display())).unwrap();
    for start in 0..2 {
        let mut daemon = Daemon::new(path.clone(), Config::load(&path).unwrap());
        daemon.reconcile();
        if start == 0 {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                if let Some(row) = list_runs(state.path(), "demo", 5).first() {
                    assert_eq!(row.status, RunStatus::InProgress);
                    assert_eq!(row.subject, "first");
                    assert!(row.id.ends_with("-gh-42"));
                    assert!(!fx.work.join("deployed").exists());
                    break;
                }
                assert!(Instant::now() < deadline, "poll missed CI in progress");
                std::thread::sleep(Duration::from_millis(50));
            }
            completed.store(true, Ordering::SeqCst);
        }
        daemon
            .command_sender("demo")
            .unwrap()
            .send(Command::WorkflowRun { id: 42 })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let runs = list_runs(state.path(), "demo", 5);
            if let Some(run) = runs.first().filter(|r| r.status.is_final()) {
                assert_eq!(
                    run.status,
                    if rerun {
                        RunStatus::Error
                    } else {
                        RunStatus::Success
                    },
                    "{run:?}"
                );
                break;
            }
            assert!(
                Instant::now() < deadline,
                "no completed run on start {start}: {runs:?}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_millis(500));
        daemon.shutdown();
    }
    stop.store(true, Ordering::Relaxed);
    server.join().unwrap();
    assert_eq!(list_runs(state.path(), "demo", 5).len(), 1);
    if rerun {
        assert!(!fx.work.join("deployed").exists());
    } else {
        assert_eq!(std::fs::read(fx.work.join("deployed")).unwrap(), b"hello");
    }
}
