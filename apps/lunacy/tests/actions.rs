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
    exercise(false, false, false);
}

#[test]
fn rerun_during_download_blocks_deploy() {
    exercise(true, false, false);
}

#[test]
fn operator_can_retry_failed_artifact_download_and_redeploy_verified_run() {
    exercise(false, true, false);
}

#[test]
fn failed_fetch_ends_queue_and_can_recover_after_remote_is_fixed() {
    exercise(false, false, true);
}

fn exercise(rerun: bool, manual: bool, broken_remote: bool) {
    let fx = common::Fixture::new();
    let state = tempfile::tempdir().unwrap();
    let sha = fx.commit("README", "demo", "first");
    if broken_remote {
        let newer = fx.commit("README", "newer", "newer");
        lunacy::model::write_last_sha(state.path(), "demo", &newer).unwrap();
        common::run(&fx.bare, &["update-ref", "refs/heads/master", &sha]);
    }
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
    let stale = Arc::new(AtomicBool::new(false));
    let moved = stale.clone();
    let mut fail_download = manual;
    let mut failed_ci = manual;
    let expected = sha.clone();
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
                run["conclusion"] = if failed_ci {
                    json!("failure")
                } else {
                    json!("success")
                };
            }
            let path = req.url().split('?').next().unwrap();
            let body = match path {
                "/repos/org/demo/branches/master" if moved.load(Ordering::SeqCst) => {
                    json!({"commit":{"sha":"b".repeat(40)}})
                }
                "/repos/org/demo/branches/master" => json!({"commit":{"sha":sha}}),
                "/repos/org/demo/actions/workflows/build.yml/runs" => {
                    json!({"workflow_runs":[run]})
                }
                "/repos/org/demo/actions/runs/42" => run.clone(),
                "/repos/org/demo/actions/runs/42/rerun" => {
                    assert_eq!(req.method(), &tiny_http::Method::Post);
                    assert!(failed_ci);
                    failed_ci = false;
                    run["run_attempt"] = json!(2);
                    run["run_started_at"] = json!("2026-12-27T17:25:11Z");
                    req.respond(tiny_http::Response::empty(201)).unwrap();
                    continue;
                }
                "/repos/org/demo/actions/runs/42/artifacts" => {
                    json!({"total_count":2,"artifacts":[{"id":13,"name":if manual {"dist"} else {"other"},"created_at":"2026-12-27T17:21:11Z","expired":false,"size_in_bytes":10},{"id":17,"created_at":"2026-12-27T17:26:11Z","name":"dist","expired":false,"size_in_bytes":archive.len(),"workflow_run":{"id":42,"head_sha":sha}}]})
                }
                "/repos/org/demo/actions/artifacts/17/zip" => {
                    if std::mem::take(&mut fail_download) {
                        req.respond(tiny_http::Response::empty(404)).unwrap();
                        continue;
                    }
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
[server]
listen='127.0.0.1:0'
token='operator'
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
    // A dirty in-place checkout must not consume the Actions claim without deploying.
    let dirty = !manual && !rerun && !broken_remote;
    if dirty {
        std::fs::write(fx.work.join("README"), "local edit").unwrap();
    }
    for start in 0..2 {
        let mut config = Config::load(&path).unwrap();
        if dirty {
            let p = &mut config.projects[0];
            p.checkout = lunacy::config::Checkout::InPlace;
            let marker = fx
                .work
                .join("deployed")
                .to_string_lossy()
                .replace('\\', "/");
            p.deploy[0].run = Some(format!(
                r#"test -f .git && test "$(cat README)" = demo && cat "$LUNACY_ARTIFACT_DIR/dist/index.html" >> '{marker}'"#
            ));
        }
        if broken_remote {
            config.projects[0].checkout = lunacy::config::Checkout::InPlace;
            if start == 0 {
                config.projects[0].remote = "missing".into();
            }
        }
        let mut daemon = Daemon::new(path.clone(), config);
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
            if let Some(run) = runs.first().filter(|r| {
                r.status.is_final()
                    && !(broken_remote && start == 1 && r.status == RunStatus::Error)
            }) {
                if broken_remote && start == 0 {
                    assert!(run.finished_at.is_some());
                    assert!(run.failed_step.as_deref().unwrap().contains("fetch"));
                    assert!(!fx.work.join("deployed").exists());
                }
                assert_eq!(
                    run.status,
                    if manual && start == 0 {
                        RunStatus::Failure
                    } else if rerun || (broken_remote && start == 0) {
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
        if manual && start == 0 {
            let failed = list_runs(state.path(), "demo", 5).remove(0);
            assert_eq!(failed.failed_step.as_deref(), Some("GitHub Actions"));
            assert!(failed
                .steps
                .iter()
                .all(|s| s.status == lunacy::model::StepStatus::Skipped));
            use lunacy::api::{self, ApiState};
            use std::io::Read;
            let commands = Default::default();
            daemon.sync_commands(&commands);
            let api = Arc::new(ApiState {
                shared: daemon.shared.clone(),
                commands,
                config_path: path.clone(),
                reloads: Default::default(),
                discord_test_guard: Default::default(),
            });
            let addr = std::net::TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap();
            std::thread::spawn(move || api::serve(api, &addr.to_string()).unwrap());
            for (count, op) in [
                (1, "retry"),
                (2, "retry"),
                (3, "deploy"),
                (4, "retry"),
                (4, "deploy"),
            ] {
                stale.store(count == 4, Ordering::SeqCst);
                let row = list_runs(state.path(), "demo", 5).remove(0);
                let deadline = Instant::now() + Duration::from_secs(10);
                let mut stream = loop {
                    if let Ok(s) = std::net::TcpStream::connect(addr) {
                        break s;
                    }
                    assert!(Instant::now() < deadline);
                    std::thread::sleep(Duration::from_millis(25));
                };
                write!(stream,"POST /api/runs/{}/{op} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer operator\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",row.id).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                let mut response = String::new();
                stream.read_to_string(&mut response).unwrap();
                if count == 4 {
                    assert!(response.starts_with("HTTP/1.1 409"), "{response}");
                    continue;
                }
                assert!(response.starts_with("HTTP/1.1 202"), "{response}");
                if count == 1 {
                    daemon
                        .command_sender("demo")
                        .unwrap()
                        .send(Command::WorkflowRun { id: 42 })
                        .unwrap();
                }
                loop {
                    let rows = list_runs(state.path(), "demo", 5);
                    if count == 1
                        && rows.len() == 2
                        && rows.iter().any(|r| {
                            r.status == RunStatus::Error
                                && r.failed_step
                                    .as_deref()
                                    .is_some_and(|s| s.contains("Downloading dist"))
                        })
                    {
                        break;
                    }
                    if count > 1
                        && rows.len() == count + 1
                        && rows[0].status == RunStatus::Success
                        && !daemon.shared.lock().unwrap().projects[0].running
                    {
                        break;
                    }
                    assert!(Instant::now() < deadline, "{rows:?}");
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
        std::thread::sleep(Duration::from_millis(500));
        daemon.shutdown();
    }
    if dirty {
        assert_eq!(
            std::fs::read_to_string(fx.work.join("README")).unwrap(),
            "local edit"
        );
    }
    if broken_remote {
        assert_eq!(
            lunacy::model::read_last_sha(state.path(), "demo"),
            Some(expected)
        );
    }
    stop.store(true, Ordering::Relaxed);
    server.join().unwrap();
    assert_eq!(
        list_runs(state.path(), "demo", 5).len(),
        if manual { 4 } else { 1 }
    );
    if manual {
        assert_eq!(
            std::fs::read(fx.work.join("deployed")).unwrap(),
            b"hellohello"
        );
    } else if rerun {
        assert!(!fx.work.join("deployed").exists());
    } else {
        assert_eq!(std::fs::read(fx.work.join("deployed")).unwrap(), b"hello");
    }
}
