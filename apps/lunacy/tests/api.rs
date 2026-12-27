//! HTTP API & WebSocket behaviour against a real Axum server on a loopback port.
#![allow(dead_code)]

use lunacy::api::{self, ApiState, Commands};
use lunacy::config::{Checkout, Config, ProjectCfg, StepCfg, StepKind};
use lunacy::daemon::{Command, ProjectState, Shared};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

struct HttpReply {
    status: u16,
    body: String,
    headers: String,
}

fn request_with_headers(
    port: u16,
    method: &str,
    path: &str,
    token: Option<&str>,
    extra_headers: &[(&str, &str)],
    body: Option<&str>,
) -> HttpReply {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n");
    if let Some(t) = token {
        req.push_str(&format!("Authorization: Bearer {t}\r\n"));
    }
    for (k, v) in extra_headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if let Some(b) = body {
        req.push_str("Content-Type: application/json\r\n");
        req.push_str(&format!("Content-Length: {}\r\n", b.len()));
    }
    req.push_str("\r\n");
    if let Some(b) = body {
        req.push_str(b);
    }
    stream.write_all(req.as_bytes()).expect("write");
    stream.flush().ok();

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader.read_line(&mut status_line).expect("status line");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);

    let mut headers = String::new();
    let mut content_length: Option<usize> = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        if line == "\r\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse().ok();
            }
        }
        headers.push_str(&line);
    }
    let mut body = String::new();
    match content_length {
        Some(n) => {
            let mut buf = vec![0u8; n];
            reader.read_exact(&mut buf).ok();
            body = String::from_utf8_lossy(&buf).to_string();
        }
        None => {
            reader.read_to_string(&mut body).ok();
        }
    }
    HttpReply {
        status,
        body,
        headers,
    }
}

fn request(
    port: u16,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&str>,
) -> HttpReply {
    request_with_headers(port, method, path, token, &[], body)
}

struct Server {
    port: u16,
    root: PathBuf,
    state_dir: PathBuf,
    config_path: PathBuf,
    shared: Arc<Mutex<Shared>>,
    commands: Commands,
    api_state: Arc<ApiState>,
    _dir: tempfile::TempDir,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Server {
    fn reset_discord_test_guard(&self) {
        self.api_state.discord_test_guard.lock().unwrap().reset();
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Ok(mut s) = self.shared.lock() {
            s.shutdown = true;
            s.ws.notify_shutdown();
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn shell_step(name: &str, run: &str) -> StepCfg {
    StepCfg {
        name: name.into(),
        kind: StepKind::Shell,
        run: Some(run.into()),
        workflow: None,
        job: None,
        event: None,
        platforms: Default::default(),
        args: Vec::new(),
        secrets: Default::default(),
        vars: Default::default(),
        only_on: Vec::new(),
        timeout: Some(60),
        cwd: None,
        shell: Some(vec!["bash".into(), "-c".into()]),
        env: Default::default(),
    }
}

fn project(root: &std::path::Path) -> ProjectCfg {
    ProjectCfg {
        name: "demo".into(),
        public: false,
        public_logs: false,
        public_commits: false,
        repo_path: root.join("repo"),
        remote: "origin".into(),
        branch: "master".into(),
        enabled: None,
        github_repo: Some("teppyboy/demo".into()),
        github_actions: None,
        github_enabled: None,
        checkout: Checkout::None,
        poll_interval: None,
        trigger_mode: None,
        step_timeout: None,
        timeout: None,
        env: Default::default(),
        contexts: Default::default(),
        discord_enabled: None,
        discord_webhook_url: None,
        discord_webhook_url_file: None,
        notify_on_start: None,
        discord_notify_on: None,
        discord_username: None,
        discord_mention_on_failure: None,
        shell: None,
        platforms: Default::default(),
        act_args: Vec::new(),
        watch_prs: false,
        deploy_refs: Vec::new(),
        watch_tags: false,
        cache: None,
        max_concurrent_runs: None,
        ci: vec![shell_step("Test", "true")],
        deploy: Vec::new(),
    }
}

/// Start a daemon-less API server with one configured project.
fn start(token: &str) -> Server {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let state_dir = root.join("state");
    std::fs::create_dir_all(&state_dir).unwrap();

    let mut cfg = Config::default();
    cfg.general.state_dir = Some(state_dir.clone());
    cfg.server = Some(lunacy::config::ServerCfg {
        listen: "127.0.0.1:0".into(),
        token: token.into(),
        guest_mode: false,
        token_file: None,
        web_root: None,
        public_url: None,
    });
    cfg.projects = vec![project(&root)];
    let config_path = root.join("config.toml");
    std::fs::write(&config_path, toml::to_string(&cfg).unwrap()).unwrap();

    // A real port, picked by the OS, then handed to tiny_http.
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);

    let shared = Arc::new(Mutex::new(Shared {
        config: cfg.clone(),
        state_dir: state_dir.clone(),
        projects: vec![ProjectState::new_public(&cfg.projects[0], &state_dir)],
        shutdown: false,
        ..Shared::default()
    }));
    let commands: Commands = Arc::new(Mutex::new(BTreeMap::new()));
    let state = Arc::new(ApiState {
        shared: shared.clone(),
        commands: commands.clone(),
        config_path: config_path.clone(),
        reloads: Arc::new(Mutex::new(0)),
        discord_test_guard: Mutex::new(api::DiscordTestGuard::default()),
    });
    let serve_state = state.clone();
    let thread = std::thread::spawn(move || {
        let _ = api::serve(serve_state, &format!("127.0.0.1:{port}"));
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    Server {
        port,
        root,
        state_dir,
        config_path,
        shared,
        commands,
        api_state: state,
        _dir: dir,
        thread: Some(thread),
    }
}

fn json(v: &str) -> serde_json::Value {
    serde_json::from_str(v).unwrap_or_else(|e| panic!("invalid JSON ({e}): {v}"))
}

#[test]
fn health_needs_no_token() {
    let s = start("secret-token");
    let r = request(s.port, "GET", "/api/health", None, None);
    assert_eq!(r.status, 200);
    let v = json(&r.body);
    assert_eq!(v["ok"], true);
    assert_eq!(v["version"], lunacy::VERSION);
    assert!(r
        .headers
        .to_lowercase()
        .contains("access-control-allow-origin: *"));
}

#[test]
fn auth_is_required_when_a_token_is_configured() {
    let s = start("secret-token");
    let r = request(s.port, "GET", "/api/projects", None, None);
    assert_eq!(r.status, 401, "{}", r.body);
    assert!(json(&r.body)["error"].is_string(), "{}", r.body);
    let r = request(s.port, "GET", "/api/projects", Some("nope"), None);
    assert_eq!(r.status, 401);
    let r = request(s.port, "GET", "/api/projects", Some("secret-token"), None);
    assert_eq!(r.status, 200, "{}", r.body);
}

#[test]
fn no_token_means_open_access() {
    let s = start("");
    let r = request(s.port, "GET", "/api/projects", None, None);
    assert_eq!(r.status, 200, "{}", r.body);
}

#[test]
fn guest_access_defaults_and_missing_token_fail_closed() {
    let s = start("");
    let get = |path| request(s.port, "GET", path, None, None);
    assert_eq!(
        json(&get("/api/access").body),
        serde_json::json!({"guest":false})
    );
    assert_eq!(get("/api/config").status, 200);
    {
        let mut shared = s.shared.lock().unwrap();
        let cfg = &mut shared.config;
        let mut legacy = serde_json::to_value(&*cfg).unwrap();
        legacy["server"]
            .as_object_mut()
            .unwrap()
            .remove("guest_mode");
        for key in ["public", "public_logs"] {
            legacy["project"][0].as_object_mut().unwrap().remove(key);
        }
        let legacy: Config = serde_json::from_value(legacy).unwrap();
        assert!(!legacy.server.unwrap().guest_mode);
        assert!(!legacy.projects[0].public && !legacy.projects[0].public_logs);
        cfg.server.as_mut().unwrap().guest_mode = true;
        assert!(cfg.validate().is_err());
    }
    assert!(matches!(get("/api/config").status, 401 | 403));
    s.shared.lock().unwrap().config.server = None;
    assert_eq!(get("/api/config").status, 403);
    assert!(ws_connect(s.port, None).is_err());
    let protected = start("operator");
    assert_eq!(
        request(protected.port, "GET", "/api/access", None, None).status,
        401
    );
}

fn guest_server() -> (Server, lunacy::model::Run, lunacy::model::Run) {
    use lunacy::model::*;
    let s = start("operator");
    let seed = |name: &str, output: &str| {
        let mut run = Run::new(
            name,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "sensitive subject".into(),
            Trigger::Manual,
            vec![Step {
                phase: Phase::Ci,
                name: "sensitive command".into(),
                status: StepStatus::Running,
                duration_ms: Some(10),
                exit_code: Some(42),
                kind: StepKind::Shell,
                substeps: vec![],
            }],
        );
        run.trigger_reason = Some("sensitive actor".into());
        persist_run(&s.state_dir, &run).unwrap();
        let path = run_log_path(&s.state_dir, name, &run.id, 0);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, output).unwrap();
        run
    };
    let public = seed("demo", "historical output\n");
    let private = seed("hidden", "sensitive output\n");
    {
        let mut shared = s.shared.lock().unwrap();
        shared.config.server.as_mut().unwrap().guest_mode = true;
        shared.config.projects[0].public = true;
        let mut hidden = project(&s.root);
        hidden.name = "hidden".into();
        shared
            .projects
            .push(ProjectState::new_public(&hidden, &s.state_dir));
        shared.config.projects.push(hidden);
        shared.projects[0].last_run = Some(public.clone());
    }
    (s, public, private)
}

fn only_keys(value: &serde_json::Value, allowed: &[&str]) {
    for key in value.as_object().unwrap().keys() {
        assert!(allowed.contains(&key.as_str()), "unexpected {key}: {value}");
    }
}

fn assert_guest_run(run: &serde_json::Value, id: &str) {
    only_keys(
        run,
        &[
            "id",
            "project",
            "status",
            "started_at",
            "finished_at",
            "steps",
        ],
    );
    assert_eq!(run["id"], id);
    assert_eq!(run["project"], "demo");
    assert!(run["started_at"].is_number());
    assert!(run["status"].is_string());
    assert!(!run.to_string().contains("sensitive"));
    let step = &run["steps"][0];
    only_keys(
        step,
        &[
            "name",
            "phase",
            "status",
            "duration_ms",
            "started_at",
            "finished_at",
        ],
    );
    assert!(step["name"].is_string());
    assert_eq!(step["status"], "running");
}

#[test]
fn guest_commits_are_opt_in_and_independent_of_logs() {
    let (s, public, _) = guest_server();
    let get = |path: &str| json(&request(s.port, "GET", path, None, None).body);
    {
        let mut shared = s.shared.lock().unwrap();
        shared.projects[0].github_repo = Some("owner/demo".into());
        shared.config.projects[0].public_commits = true;
    }
    let project = get("/api/projects/demo");
    assert_eq!(project["github_repo"], "owner/demo");
    assert_eq!(project["branch"], "master");
    assert_eq!(project["public_logs"], false);
    let detail = format!("/api/runs/{}", public.id);
    for run in [
        &project["last_run"],
        &get("/api/projects/demo/runs")[0],
        &get(&detail),
    ] {
        assert_eq!(run["sha"], public.sha);
        assert_eq!(run["subject"], public.subject);
        assert!(!run.to_string().contains("sensitive command"));
        assert!(run.get("trigger_reason").is_none());
    }
    s.shared.lock().unwrap().config.projects[0].public_commits = false;
    assert_guest_run(&get(&detail), &public.id);
}

#[test]
fn guest_http_allowlist_redaction_and_log_revocation() {
    use serde_json::json;
    let (s, public, private) = guest_server();
    let get = |path: &str| request(s.port, "GET", path, None, None);
    let operator = |path: &str| request(s.port, "GET", path, Some("operator"), None);
    assert_eq!(json(&get("/api/access").body), json!({"guest":true}));
    assert_eq!(json(&operator("/api/access").body), json!({"guest":false}));
    assert_eq!(
        request(s.port, "GET", "/api/projects", Some("wrong"), None).status,
        401
    );
    assert_eq!(
        request_with_headers(
            s.port,
            "GET",
            "/api/projects",
            None,
            &[("Authorization", "Basic invalid")],
            None
        )
        .status,
        401
    );
    for path in [
        "/api/config",
        "/api/system",
        "/api/deploy/checks",
        "/api/projects/demo/workflows",
        "/api/unknown",
    ] {
        assert_eq!(get(path).status, 403, "{path}");
    }
    for path in ["/api/config", "/api/system", "/api/projects/hidden"] {
        assert_eq!(operator(path).status, 200, "{path}");
    }
    for path in [
        "/api/projects/demo/trigger",
        "/api/projects/demo/deploy",
        "/api/projects/demo/cancel",
        "/api/projects/demo/cache/clear",
        "/api/discord/test",
        "/api/cache/clear",
        &format!("/api/runs/{}/retry", public.id),
        &format!("/api/runs/{}/cancel", public.id),
        &format!("/api/runs/{}/deploy", public.id),
    ] {
        assert_eq!(
            request(s.port, "POST", path, None, Some("{}")).status,
            403,
            "{path}"
        );
    }
    assert_eq!(
        request(s.port, "PUT", "/api/config", None, Some("invalid")).status,
        403
    );
    assert_eq!(
        request(
            s.port,
            "PUT",
            "/api/config",
            Some("operator"),
            Some("invalid")
        )
        .status,
        400
    );
    let detail = json(&get("/api/projects/demo").body);
    only_keys(
        &detail,
        &[
            "name",
            "enabled",
            "running",
            "current_run",
            "active_runs",
            "last_run",
            "public_logs",
        ],
    );
    assert_eq!(detail["name"], "demo");
    assert_eq!(detail["public_logs"], false);
    assert_guest_run(&detail["last_run"], &public.id);
    assert_eq!(json(&get("/api/projects").body), json!([detail]));
    let run_path = format!("/api/runs/{}", public.id);
    let run = json(&get(&run_path).body);
    assert_guest_run(&run, &public.id);
    assert_eq!(json(&get("/api/projects/demo/runs").body), json!([run]));
    assert!(operator(&run_path).body.contains("sensitive"));
    let mut live = public.clone();
    live.id = "demo-999999-abcdef0".into();
    {
        let mut shared = s.shared.lock().unwrap();
        shared.projects[0].running = true;
        shared.projects[0].current_run = Some(live.clone());
    }
    assert_guest_run(
        &json(&get(&format!("/api/runs/{}", live.id)).body),
        &live.id,
    );
    let active = json(&get("/api/projects/demo").body);
    assert_guest_run(&active["current_run"], &live.id);
    assert_guest_run(&active["active_runs"][0], &live.id);
    let log = format!("{run_path}/steps/0/log");
    let not_found = |path: &str| {
        let r = get(path);
        assert_eq!(r.status, 404, "{path}: {}", r.body);
        r.body
    };
    for suffix in ["", "/runs"] {
        assert_eq!(
            not_found(&format!("/api/projects/hidden{suffix}")),
            not_found(&format!("/api/projects/unknown{suffix}"))
        );
    }
    for suffix in ["", "/steps/0/log"] {
        assert_eq!(
            not_found(&format!("/api/runs/{}{suffix}", private.id)),
            not_found(&format!("/api/runs/unknown{suffix}"))
        );
    }
    let denied = not_found("/api/runs/unknown/steps/0/log");
    assert_eq!(not_found(&log), denied);
    assert_eq!(operator(&log).body, "historical output\n");
    s.shared.lock().unwrap().config.projects[0].public_logs = true;
    assert_eq!(get(&log).body, "historical output\n");
    assert_eq!(not_found(&format!("{run_path}/steps/9/log")), denied);
    s.shared.lock().unwrap().config.projects[0].public = false;
    assert_eq!(not_found(&log), denied);
    assert_eq!(not_found(&run_path), not_found("/api/runs/unknown"));
    assert_eq!(json(&get("/api/projects").body), json!([]));
}

#[test]
fn projects_shape_matches_the_contract() {
    let s = start("");
    let r = request(s.port, "GET", "/api/projects", None, None);
    assert_eq!(r.status, 200, "{}", r.body);
    let v = json(&r.body);
    let list = v.as_array().expect("array");
    assert_eq!(list.len(), 1);
    let p = &list[0];
    assert_eq!(p["name"], "demo");
    assert_eq!(p["branch"], "master");
    assert_eq!(p["github_repo"], "teppyboy/demo");
    assert_eq!(p["running"], false);
    assert!(p["upstream_sha"].is_null());
    assert!(p["last_sha"].is_null());
    assert!(p["current_run"].is_null());
    assert!(p["last_run"].is_null());

    let r = request(s.port, "GET", "/api/projects/demo", None, None);
    assert_eq!(r.status, 200);
    assert_eq!(json(&r.body)["name"], "demo");
    let r = request(s.port, "GET", "/api/projects/nope", None, None);
    assert_eq!(r.status, 404);

    let r = request(s.port, "GET", "/api/projects/demo/runs", None, None);
    assert_eq!(r.status, 200);
    assert_eq!(r.body.trim(), "[]");
}

#[test]
fn trigger_queues_a_run_and_it_shows_up() {
    let s = start("");
    let sha = "0123456789abcdef0123456789abcdef01234567";

    // No worker attached yet: 503.
    let r = request(
        s.port,
        "POST",
        "/api/projects/demo/trigger",
        None,
        Some(&format!(r#"{{"sha": "{sha}", "force": true}}"#)),
    );
    assert_eq!(r.status, 503, "{}", r.body);

    // An unknown project is 404 before any worker lookup.
    let r = request(
        s.port,
        "POST",
        "/api/projects/nope/trigger",
        None,
        Some("{}"),
    );
    assert_eq!(r.status, 404);

    // With a worker attached and a known upstream sha, the trigger is accepted.
    {
        let mut guard = s.shared.lock().unwrap();
        guard.projects[0].upstream_sha = Some(sha.to_string());
    }
    let (tx, rx) = std::sync::mpsc::channel();
    s.commands.lock().unwrap().insert("demo".into(), tx);

    let r = request(
        s.port,
        "POST",
        "/api/projects/demo/trigger",
        None,
        Some(r#"{"sha": null, "force": false}"#),
    );
    assert_eq!(r.status, 202, "{}", r.body);
    assert_eq!(json(&r.body)["queued"], true);
    let cmd = rx.recv_timeout(Duration::from_secs(5)).expect("command");
    match cmd {
        Command::Trigger {
            sha: target,
            trigger,
            ..
        } => {
            assert_eq!(target, None, "the worker picks its own upstream sha");
            assert_eq!(trigger, lunacy::model::Trigger::Manual);
        }
        other => panic!("unexpected command: {other:?}"),
    }

    // A run written to the state dir appears in the run list.
    let run = lunacy::model::Run::new(
        "demo",
        sha,
        "feat: from the api".into(),
        lunacy::model::Trigger::Manual,
        vec![lunacy::model::Step {
            phase: lunacy::model::Phase::Ci,
            name: "Test".into(),
            status: lunacy::model::StepStatus::Success,
            duration_ms: Some(12),
            exit_code: Some(0),
            kind: StepKind::Shell,
            substeps: Vec::new(),
        }],
    );
    lunacy::model::persist_run(&s.state_dir, &run).unwrap();
    let r = request(s.port, "GET", "/api/projects/demo/runs?limit=5", None, None);
    assert_eq!(r.status, 200);
    let list = json(&r.body);
    let list = list.as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["id"], run.id);
    assert_eq!(list[0]["sha"], sha);
    assert_eq!(list[0]["subject"], "feat: from the api");
    assert_eq!(list[0]["status"], "running");
    assert_eq!(list[0]["steps"][0]["name"], "Test");
    assert_eq!(list[0]["steps"][0]["kind"], "shell");
}

#[test]
fn run_detail_and_log_tail() {
    let s = start("");
    let run = lunacy::model::Run::new(
        "demo",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "feat: logs".into(),
        lunacy::model::Trigger::Poll,
        vec![lunacy::model::Step {
            phase: lunacy::model::Phase::Ci,
            name: "Test".into(),
            status: lunacy::model::StepStatus::Failure,
            duration_ms: Some(30),
            exit_code: Some(1),
            kind: StepKind::Shell,
            substeps: Vec::new(),
        }],
    );
    let log = lunacy::model::run_log_path(&s.state_dir, "demo", &run.id, 0);
    std::fs::create_dir_all(log.parent().unwrap()).unwrap();
    let body: String = (0..100).map(|i| format!("line {i}\n")).collect();
    std::fs::write(&log, &body).unwrap();
    lunacy::model::persist_run(&s.state_dir, &run).unwrap();

    let r = request(s.port, "GET", &format!("/api/runs/{}", run.id), None, None);
    assert_eq!(r.status, 200, "{}", r.body);
    let v = json(&r.body);
    assert_eq!(v["id"], run.id);
    assert_eq!(v["steps"][0]["status"], "failure");

    let r = request(
        s.port,
        "GET",
        &format!("/api/runs/{}/steps/0/log", run.id),
        None,
        None,
    );
    assert_eq!(r.status, 200);
    assert!(
        r.headers
            .to_lowercase()
            .contains("content-type: text/plain"),
        "{}",
        r.headers
    );
    assert!(r.body.contains("line 0"), "{}", r.body);
    assert!(r.body.contains("line 99"));

    let r = request(
        s.port,
        "GET",
        &format!("/api/runs/{}/steps/0/log?tail=5", run.id),
        None,
        None,
    );
    assert_eq!(r.status, 200);
    assert_eq!(r.body.lines().count(), 5, "{}", r.body);
    assert!(r.body.contains("line 99"));

    let r = request(
        s.port,
        "GET",
        &format!("/api/runs/{}/steps/99/log", run.id),
        None,
        None,
    );
    assert_eq!(r.status, 404);
    let r = request(s.port, "GET", "/api/runs/nope", None, None);
    assert_eq!(r.status, 404);
}

#[test]
fn config_get_masks_secrets_and_put_roundtrips() {
    let s = start("ui-token");
    {
        let mut guard = s.shared.lock().unwrap();
        guard.config.github = Some(lunacy::config::GithubCfg {
            mode: None,
            token: Some("ghp_realtoken".into()),
            token_file: None,
            api_url: None,
            webhook_secret: None,
            webhook_secret_file: None,
            app: None,
        });
        guard.config.discord = Some(lunacy::config::DiscordCfg {
            webhook_url: Some("https://discord.com/api/webhooks/a/b".into()),
            webhook_url_file: None,
            notify_on_start: false,
            ..Default::default()
        });
    }

    let r = request(s.port, "GET", "/api/config", Some("ui-token"), None);
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(!r.body.contains("ghp_realtoken"), "{}", r.body);
    assert!(!r.body.contains("api/webhooks/a/b"), "{}", r.body);
    assert!(r.body.contains("********"), "{}", r.body);
    let mut sent = json(&r.body);

    // PUT the masked document back with an edit; the secrets must be kept.
    sent["general"]["poll_interval"] = serde_json::json!(77);
    let r = request(
        s.port,
        "PUT",
        "/api/config",
        Some("ui-token"),
        Some(&sent.to_string()),
    );
    assert_eq!(r.status, 200, "{}", r.body);
    let written = std::fs::read_to_string(&s.config_path).unwrap();
    assert!(written.contains("poll_interval = 77"), "{written}");
    assert!(
        written.contains("ghp_realtoken"),
        "secret kept on disk: {written}"
    );
    assert!(!written.contains("********"), "{written}");
    assert_eq!(s.shared.lock().unwrap().config.general.poll_interval, 77);
    // The previous file is kept as a backup.
    assert!(s.config_path.with_extension("toml.bak").is_file());
}

#[test]
fn config_put_rejects_invalid_input_with_a_field() {
    let s = start("");
    let r = request(s.port, "GET", "/api/config", None, None);
    let mut doc = json(&r.body);
    // Break a documented rule: checks mode without an app.
    doc["github"] = serde_json::json!({"mode": "checks", "token": "x"});
    let r = request(s.port, "PUT", "/api/config", None, Some(&doc.to_string()));
    assert_eq!(r.status, 400, "{}", r.body);
    assert_eq!(json(&r.body)["field"], "github.mode", "{}", r.body);

    let r = request(s.port, "PUT", "/api/config", None, Some("{not json"));
    assert_eq!(r.status, 400);
    assert!(json(&r.body)["field"].is_null());
}

#[test]
fn workflows_endpoint_parses_the_repo() {
    let s = start("");
    let dir = s.root.join("repo").join(".github").join("workflows");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("ci.yml"),
        "name: Flutter CI\njobs:\n  ubuntu:\n    name: Analyze, test and build Web\n    runs-on: ubuntu-latest\n  windows:\n    name: Build Windows\n    runs-on: windows-latest\n",
    )
    .unwrap();

    let r = request(s.port, "GET", "/api/projects/demo/workflows", None, None);
    assert_eq!(r.status, 200, "{}", r.body);
    let v = json(&r.body);
    let list = v.as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["file"], ".github/workflows/ci.yml");
    assert_eq!(list[0]["name"], "Flutter CI");
    let jobs = list[0]["jobs"].as_array().unwrap();
    assert_eq!(jobs.len(), 2);
    assert!(
        jobs.iter().any(|j| j["id"] == "ubuntu"
            && j["name"] == "Analyze, test and build Web"
            && j["runs_on"][0] == "ubuntu-latest"),
        "{jobs:?}"
    );
    assert!(
        jobs.iter()
            .any(|j| j["id"] == "windows" && j["runs_on"][0] == "windows-latest"),
        "{jobs:?}"
    );

    // `?repo_path=` also works, for the "new project" form.
    let other = s.root.join("other");
    std::fs::create_dir_all(other.join(".github/workflows")).unwrap();
    std::fs::write(
        other.join(".github/workflows/x.yml"),
        "jobs:\n  a:\n    runs-on: [self-hosted, linux]\n",
    )
    .unwrap();
    let r = request(
        s.port,
        "GET",
        &format!(
            "/api/projects/anything/workflows?repo_path={}",
            other.to_string_lossy().replace('/', "%2F")
        ),
        None,
        None,
    );
    assert_eq!(r.status, 200, "{}", r.body);
    let v = json(&r.body);
    assert_eq!(v[0]["jobs"][0]["runs_on"][0], "self-hosted", "{v}");
}

#[test]
fn system_endpoint_reports_diagnostics() {
    let s = start("");
    let r = request(s.port, "GET", "/api/system", None, None);
    assert_eq!(r.status, 200, "{}", r.body);
    let v = json(&r.body);
    assert!(v["os"].is_string());
    assert_eq!(v["version"], lunacy::VERSION);
    assert!(v["config_path"].is_string());
    assert_eq!(v["max_concurrent_runs"], 1);
    assert_eq!(v["act_max_concurrent"], 1);
    assert!(v["act"].is_object());
    assert!(v["docker"]["ok"].is_boolean());
    assert!(v["git"].is_object());
}

#[test]
fn webhook_404s_without_a_secret_and_rejects_a_bad_signature() {
    let s = start("");
    let r = request(s.port, "POST", "/api/github/webhook", None, Some("{}"));
    assert_eq!(r.status, 404, "{}", r.body);

    {
        let mut guard = s.shared.lock().unwrap();
        guard.config.github = Some(lunacy::config::GithubCfg {
            mode: None,
            token: Some("x".into()),
            token_file: None,
            api_url: None,
            webhook_secret: None,
            webhook_secret_file: None,
            app: Some(lunacy::config::AppCfg {
                app_id: 1,
                private_key_path: None,
                private_key: Some("k".into()),
                installation_id: Some(1),
                webhook_secret: Some("hooksecret".into()),
                webhook_secret_file: None,
            }),
        });
    }
    let r = request(
        s.port,
        "POST",
        "/api/github/webhook",
        None,
        Some(r#"{"action":"rerequested"}"#),
    );
    assert_eq!(r.status, 401, "{}", r.body);

    // A valid signature is covered by the unit test
    // `api::tests::webhook_signature_roundtrip`.
}

#[test]
fn other_paths_are_404() {
    let s = start("");
    let r = request(s.port, "GET", "/api/does-not-exist", None, None);
    assert_eq!(r.status, 404);
    assert!(json(&r.body)["error"].is_string());
    let r = request(s.port, "DELETE", "/api/projects", None, None);
    assert_eq!(r.status, 404);
}

#[test]
fn cancel_run_and_project_endpoints() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let s = start("secret-token");

    // Auth is required on both cancel endpoints.
    let r = request(s.port, "POST", "/api/projects/demo/cancel", None, None);
    assert_eq!(r.status, 401, "{}", r.body);
    let r = request(s.port, "POST", "/api/runs/nope/cancel", None, None);
    assert_eq!(r.status, 401, "{}", r.body);

    // Unknown project -> 404; idle project -> 409.
    let r = request(
        s.port,
        "POST",
        "/api/projects/unknown/cancel",
        Some("secret-token"),
        None,
    );
    assert_eq!(r.status, 404, "{}", r.body);
    assert_eq!(json(&r.body)["error"], "project not found");

    let r = request(
        s.port,
        "POST",
        "/api/projects/demo/cancel",
        Some("secret-token"),
        None,
    );
    assert_eq!(r.status, 409, "{}", r.body);
    assert_eq!(json(&r.body)["error"], "project is not running");

    // Unknown run -> 404.
    let r = request(
        s.port,
        "POST",
        "/api/runs/does-not-exist/cancel",
        Some("secret-token"),
        None,
    );
    assert_eq!(r.status, 404, "{}", r.body);
    assert_eq!(json(&r.body)["error"], "run not found");

    // Finished run on disk -> 409.
    let mut finished = lunacy::model::Run::new(
        "demo",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "feat: done".into(),
        lunacy::model::Trigger::Manual,
        Vec::new(),
    );
    finished.status = lunacy::model::RunStatus::Success;
    lunacy::model::persist_run(&s.state_dir, &finished).unwrap();

    let r = request(
        s.port,
        "POST",
        &format!("/api/runs/{}/cancel", finished.id),
        Some("secret-token"),
        None,
    );
    assert_eq!(r.status, 409, "{}", r.body);
    assert_eq!(json(&r.body)["error"], "run is not running");

    // Active run -> 202 and sets the cancel flag!
    let active = lunacy::model::Run::new(
        "demo",
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        "feat: running".into(),
        lunacy::model::Trigger::Manual,
        Vec::new(),
    );
    let cancel_flag = Arc::new(AtomicBool::new(false));
    {
        let mut guard = s.shared.lock().unwrap();
        guard.projects[0].running = true;
        guard.projects[0].current_run = Some(active.clone());
        guard.projects[0].cancel = Some(cancel_flag.clone());
    }

    let r = request(
        s.port,
        "POST",
        &format!("/api/runs/{}/cancel", active.id),
        Some("secret-token"),
        None,
    );
    assert_eq!(r.status, 202, "{}", r.body);
    let v = json(&r.body);
    assert_eq!(v["cancelling"], true);
    assert_eq!(v["run_id"], active.id);
    assert_eq!(v["project"], "demo");
    assert!(cancel_flag.load(Ordering::SeqCst));

    // Reset flag and cancel via project endpoint.
    cancel_flag.store(false, Ordering::SeqCst);
    let r = request(
        s.port,
        "POST",
        "/api/projects/demo/cancel",
        Some("secret-token"),
        None,
    );
    assert_eq!(r.status, 202, "{}", r.body);
    let v = json(&r.body);
    assert_eq!(v["cancelling"], true);
    assert_eq!(v["run_id"], active.id);
    assert_eq!(v["project"], "demo");
    assert!(cancel_flag.load(Ordering::SeqCst));
}

#[test]
fn deploy_checks_endpoint_reports_project_readiness() {
    let s = start("tok");

    // Auth required.
    let r = request(s.port, "GET", "/api/deploy/checks", None, None);
    assert_eq!(r.status, 401, "{}", r.body);

    // Initialize a real local git repo at s.root/repo with a remote and deploy script.
    let repo = s.root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(args)
            .output()
            .expect("git");
        assert!(out.status.success(), "git {args:?} failed");
    };
    git(&["init", "-b", "master"]);
    git(&["config", "user.email", "lunacy@example.invalid"]);
    git(&["config", "user.name", "lunacy"]);
    std::fs::write(repo.join("README.md"), "hi\n").unwrap();
    git(&["add", "README.md"]);
    git(&["commit", "-m", "init"]);
    git(&[
        "remote",
        "add",
        "origin",
        "https://github.com/teppyboy/demo.git",
    ]);

    {
        let mut guard = s.shared.lock().unwrap();
        guard.config.general.step_timeout = Some(1800);
        guard.config.projects[0].timeout = Some(3600);
        guard.config.projects[0].deploy = vec![shell_step("Publish", "bash scripts/deploy.sh")];
    }

    let r = request(s.port, "GET", "/api/deploy/checks", Some("tok"), None);
    assert_eq!(r.status, 200, "{}", r.body);
    let v = json(&r.body);
    assert_eq!(v["os"], lunacy::config::Os::current().as_str());
    assert_eq!(v["default_step_timeout"], 1800);
    assert_eq!(v["github_enabled"], false);
    assert_eq!(v["github_mode"], "status");
    assert_eq!(v["discord_global"], false);
    assert_eq!(v["cache_enabled"], true);
    assert!(v["cache_dir"].as_str().unwrap_or("").ends_with("cache"));

    let p = &v["projects"][0];
    assert_eq!(p["name"], "demo");
    assert_eq!(p["checkout"], "none");
    assert_eq!(p["watch_prs"], false);
    assert_eq!(p["deploy_refs"], serde_json::json!([]));
    assert_eq!(p["cache_enabled"], true);
    assert_eq!(p["pipeline_timeout"], 3600);
    assert_eq!(p["step_timeout"], 1800);
    assert_eq!(p["git"]["repo_exists"], true);
    assert_eq!(p["git"]["is_git_repo"], true);
    assert_eq!(p["git"]["remote_ok"], true);
    assert_eq!(p["git"]["dirty"], false);
    assert_eq!(p["overall"], "error"); // scripts/deploy.sh missing
    assert_eq!(p["deploy_steps"][0]["name"], "Publish");
    assert_eq!(p["deploy_steps"][0]["kind"], "shell");
    assert_eq!(p["deploy_steps"][0]["effective_timeout"], 60);

    // Add and commit the missing script -> overall becomes "ok".
    std::fs::create_dir_all(repo.join("scripts")).unwrap();
    std::fs::write(repo.join("scripts/deploy.sh"), "#!/bin/sh\ntrue\n").unwrap();
    git(&["add", "scripts/deploy.sh"]);
    git(&["commit", "-m", "add deploy script"]);
    let r = request(s.port, "GET", "/api/deploy/checks", Some("tok"), None);
    assert_eq!(r.status, 200, "{}", r.body);
    let v = json(&r.body);
    assert_eq!(v["projects"][0]["overall"], "ok", "{v}");
}

#[test]
fn force_deploy_project_and_run_endpoints() {
    let s = start("tok");
    let sha = "1111111111111111111111111111111111111111";

    // Auth required on both deploy endpoints.
    assert_eq!(
        request(s.port, "POST", "/api/projects/demo/deploy", None, None).status,
        401
    );
    assert_eq!(
        request(s.port, "POST", "/api/runs/nope/deploy", None, None).status,
        401
    );

    // Unknown project -> 404.
    assert_eq!(
        request(
            s.port,
            "POST",
            "/api/projects/nope/deploy",
            Some("tok"),
            None
        )
        .status,
        404
    );

    // Project with no deploy steps -> 400.
    let r = request(
        s.port,
        "POST",
        "/api/projects/demo/deploy",
        Some("tok"),
        None,
    );
    assert_eq!(r.status, 400, "{}", r.body);

    // Add a deploy step and attach a worker.
    {
        let mut guard = s.shared.lock().unwrap();
        guard.config.projects[0].deploy = vec![shell_step("Publish", "true")];
        guard.projects[0].upstream_sha = Some(sha.to_string());
    }
    let (tx, rx) = std::sync::mpsc::channel();
    s.commands.lock().unwrap().insert("demo".into(), tx);

    // Project currently running -> 409.
    s.shared.lock().unwrap().projects[0].running = true;
    assert_eq!(
        request(
            s.port,
            "POST",
            "/api/projects/demo/deploy",
            Some("tok"),
            None
        )
        .status,
        409
    );
    s.shared.lock().unwrap().projects[0].running = false;

    // Default skip_ci = true -> deploy_only = true, force_deploy = true.
    let r = request(
        s.port,
        "POST",
        "/api/projects/demo/deploy",
        Some("tok"),
        None,
    );
    assert_eq!(r.status, 202, "{}", r.body);
    let v = json(&r.body);
    assert_eq!(v["queued"], true);
    assert_eq!(v["sha"], sha);
    assert_eq!(v["deploy_only"], true);
    match rx.recv_timeout(Duration::from_secs(5)).expect("cmd") {
        Command::Trigger {
            sha: got_sha,
            force,
            trigger,
            deploy_only,
            force_deploy,
            reserved,
            ..
        } => {
            if let Some((slot, _)) = reserved {
                s.shared.lock().unwrap().projects[0].release_pending_slot(slot);
            }
            assert_eq!(got_sha.as_deref(), Some(sha));
            assert!(force);
            assert_eq!(trigger, lunacy::model::Trigger::ForceDeploy);
            assert!(deploy_only);
            assert!(force_deploy);
        }
        other => panic!("unexpected command: {other:?}"),
    }

    // Explicit sha + skip_ci = false -> deploy_only = false.
    let sha2 = "2222222222222222222222222222222222222222";
    let r = request(
        s.port,
        "POST",
        "/api/projects/demo/deploy",
        Some("tok"),
        Some(&format!(r#"{{"sha": "{sha2}", "skip_ci": false}}"#)),
    );
    assert_eq!(r.status, 202, "{}", r.body);
    assert_eq!(json(&r.body)["deploy_only"], false);
    match rx.recv_timeout(Duration::from_secs(5)).expect("cmd") {
        Command::Trigger {
            sha: got_sha,
            deploy_only,
            force_deploy,
            reserved,
            ..
        } => {
            if let Some((slot, _)) = reserved {
                s.shared.lock().unwrap().projects[0].release_pending_slot(slot);
            }
            assert_eq!(got_sha.as_deref(), Some(sha2));
            assert!(!deploy_only);
            assert!(force_deploy);
        }
        other => panic!("unexpected command: {other:?}"),
    }

    // POST /api/runs/{id}/deploy: unknown run -> 404.
    assert_eq!(
        request(
            s.port,
            "POST",
            "/api/runs/missing/deploy",
            Some("tok"),
            None
        )
        .status,
        404
    );

    // PR run rejected with 400 by default!
    let mut pr_run = lunacy::model::Run::new(
        "demo",
        sha2,
        "feat: pr".into(),
        lunacy::model::Trigger::PullRequest,
        Vec::new(),
    );
    pr_run.pr_number = Some(19);
    pr_run.pr_head_ref = Some("feat/pr-19".into());
    pr_run.git_ref = Some("feat/pr-19".into());
    lunacy::model::persist_run(&s.state_dir, &pr_run).unwrap();

    let r = request(
        s.port,
        "POST",
        &format!("/api/runs/{}/deploy", pr_run.id),
        Some("tok"),
        None,
    );
    assert_eq!(r.status, 400, "{}", r.body);
    assert_eq!(json(&r.body)["error"], "cannot deploy a pull request build");

    // Normal run deploys on exact sha and git_ref.
    let mut tag_run = lunacy::model::Run::new(
        "demo",
        sha,
        "release: v1.0.0".into(),
        lunacy::model::Trigger::Tag,
        Vec::new(),
    );
    tag_run.git_ref = Some("tags/v1.0.0".into());
    lunacy::model::persist_run(&s.state_dir, &tag_run).unwrap();

    let r = request(
        s.port,
        "POST",
        &format!("/api/runs/{}/deploy", tag_run.id),
        Some("tok"),
        None,
    );
    assert_eq!(r.status, 202, "{}", r.body);
    let v = json(&r.body);
    assert_eq!(v["queued"], true);
    assert_eq!(v["sha"], sha);
    assert_eq!(v["deploy_only"], true);
    assert_eq!(v["run_id"], tag_run.id);
    match rx.recv_timeout(Duration::from_secs(5)).expect("cmd") {
        Command::Trigger {
            sha: got_sha,
            trigger,
            git_ref,
            deploy_only,
            force_deploy,
            reserved,
            ..
        } => {
            if let Some((slot, _)) = reserved {
                s.shared.lock().unwrap().projects[0].release_pending_slot(slot);
            }
            assert_eq!(got_sha.as_deref(), Some(sha));
            assert_eq!(trigger, lunacy::model::Trigger::ForceDeploy);
            assert_eq!(git_ref.as_deref(), Some("tags/v1.0.0"));
            assert!(deploy_only);
            assert!(force_deploy);
        }
        other => panic!("unexpected command: {other:?}"),
    }

    // Extended POST /api/projects/{name}/trigger with pr_number & deploy_only.
    let r = request(
        s.port,
        "POST",
        "/api/projects/demo/trigger",
        Some("tok"),
        Some(r#"{"pr_number": 7, "ref": "feat/seven"}"#),
    );
    assert_eq!(r.status, 202, "{}", r.body);
    match rx.recv_timeout(Duration::from_secs(5)).expect("cmd") {
        Command::Trigger {
            trigger,
            pr,
            git_ref,
            ..
        } => {
            assert_eq!(trigger, lunacy::model::Trigger::PullRequest);
            assert_eq!(pr.as_ref().map(|p| p.number), Some(7));
            assert_eq!(git_ref.as_deref(), Some("feat/seven"));
        }
        other => panic!("unexpected command: {other:?}"),
    }
}

#[test]
fn cache_clear_endpoints_remove_disk_caches() {
    let s = start("tok");
    let cache_root = s.state_dir.join("cache");
    let act_actions = cache_root.join("act-actions");
    let act_actions_slot1 = cache_root.join("act-actions-slot-1");
    let act_cache_server = cache_root.join("act-cache-server");
    let act_cache_server_slot1 = cache_root.join("act-cache-server-slot-1");
    let demo_cache = cache_root.join("projects").join("demo");
    let demo_slot1_cache = cache_root.join("projects").join("demo-slot-1");
    let other_cache = cache_root.join("projects").join("other");
    let unrelated_file = cache_root.join("keep.txt");
    let unrelated_dir = cache_root.join("unrelated-dir");
    std::fs::create_dir_all(&act_actions).unwrap();
    std::fs::create_dir_all(&act_actions_slot1).unwrap();
    std::fs::create_dir_all(&act_cache_server).unwrap();
    std::fs::create_dir_all(&act_cache_server_slot1).unwrap();
    std::fs::create_dir_all(&demo_cache).unwrap();
    std::fs::create_dir_all(&demo_slot1_cache).unwrap();
    std::fs::create_dir_all(&other_cache).unwrap();
    std::fs::create_dir_all(&unrelated_dir).unwrap();
    std::fs::write(act_actions.join("a"), "1").unwrap();
    std::fs::write(act_actions_slot1.join("a1"), "1").unwrap();
    std::fs::write(act_cache_server.join("s"), "4").unwrap();
    std::fs::write(act_cache_server_slot1.join("s1"), "4").unwrap();
    std::fs::write(demo_cache.join("b"), "2").unwrap();
    std::fs::write(demo_slot1_cache.join("b1"), "2").unwrap();
    std::fs::write(other_cache.join("c"), "3").unwrap();
    std::fs::write(&unrelated_file, "do-not-delete").unwrap();
    std::fs::write(unrelated_dir.join("note.txt"), "keep-me").unwrap();

    // Auth required.
    assert_eq!(
        request(s.port, "POST", "/api/cache/clear", None, None).status,
        401
    );
    assert_eq!(
        request(s.port, "POST", "/api/projects/demo/cache/clear", None, None).status,
        401
    );

    // Unknown project -> 404.
    assert_eq!(
        request(
            s.port,
            "POST",
            "/api/projects/nope/cache/clear",
            Some("tok"),
            None
        )
        .status,
        404
    );

    // Clear single project cache -> removes projects/demo, leaves projects/other and act-actions.
    let r = request(
        s.port,
        "POST",
        "/api/projects/demo/cache/clear",
        Some("tok"),
        None,
    );
    assert_eq!(r.status, 200, "{}", r.body);
    let v = json(&r.body);
    assert_eq!(v["cleared"], true);
    assert_eq!(v["project"], "demo");
    assert!(!demo_cache.exists());
    assert!(!demo_slot1_cache.exists());
    assert!(other_cache.is_dir());
    assert!(act_actions.is_dir());
    assert!(act_actions_slot1.is_dir());

    // Clear all caches -> removes managed subdirs (including -slot-*) only, leaves unrelated sibling files/dirs untouched.
    let r = request(s.port, "POST", "/api/cache/clear", Some("tok"), None);
    assert_eq!(r.status, 200, "{}", r.body);
    let v = json(&r.body);
    assert_eq!(v["cleared"], true);
    assert!(!other_cache.exists());
    assert!(!act_actions.exists());
    assert!(!act_actions_slot1.exists());
    assert!(!act_cache_server.exists());
    assert!(!act_cache_server_slot1.exists());
    assert!(unrelated_file.is_file(), "unrelated file must remain");
    assert!(
        unrelated_dir.join("note.txt").is_file(),
        "unrelated sibling directory must remain"
    );
}

#[test]
fn actions_only_dispatches_signed_eligible_workflow_runs() {
    use serde_json::json;
    let s = start("tok");
    let (tx, rx) = std::sync::mpsc::channel();
    s.commands.lock().unwrap().insert("demo".into(), tx);
    s.shared.lock().unwrap().config.github = Some(lunacy::config::GithubCfg {
        mode: None,
        token: None,
        token_file: None,
        api_url: None,
        webhook_secret: Some("hook".into()),
        webhook_secret_file: None,
        app: None,
    });
    let send = |event: &str, payload: &serde_json::Value| {
        let body = payload.to_string();
        let sig = api::signature_header("hook", body.as_bytes());
        let r = request_with_headers(
            s.port,
            "POST",
            "/api/github/webhook",
            None,
            &[("X-GitHub-Event", event), ("X-Hub-Signature-256", &sig)],
            Some(&body),
        );
        assert_eq!(r.status, 202, "{}", r.body);
        json(&r.body)["queued"].as_bool().unwrap()
    };
    let repo = json!({"full_name":"TeppyBoy/Demo"});
    let payload = json!({"action":"completed","repository":repo,"workflow_run":{
        "id":42,"run_attempt":1,"event":"push","status":"completed","conclusion":"success",
        "path":".github/workflows/build.yml","head_branch":"master","head_repository":repo,
        "head_sha":"a".repeat(40),"workflow_id":123
    }});
    assert!(!send("workflow_run", &payload)); // Legacy project
    {
        let mut shared = s.shared.lock().unwrap();
        let p = &mut shared.config.projects[0];
        p.ci.clear();
        p.deploy = vec![shell_step("deploy", "true")];
        p.github_actions = Some(lunacy::config::GithubActionsCfg {
            workflow: "build.yml".into(),
            artifacts: vec!["dist".into()],
            deploy_refs: vec!["master".into()],
        });
    }
    assert!(send("workflow_run", &payload));
    assert!(matches!(rx.try_recv(), Ok(Command::WorkflowRun { id: 42 })));
    for (action, status, conclusion) in [
        ("requested", "queued", None),
        ("in_progress", "in_progress", None),
        ("completed", "completed", Some("failure")),
        ("completed", "completed", Some("cancelled")),
    ] {
        let mut update = payload.clone();
        update["action"] = json!(action);
        update["workflow_run"]["status"] = json!(status);
        update["workflow_run"]["conclusion"] = json!(conclusion);
        assert!(send("workflow_run", &update));
        assert!(matches!(rx.try_recv(), Ok(Command::WorkflowRun { id: 42 })));
    }
    for (field, value) in [
        ("event", json!("pull_request")),
        ("run_attempt", json!(2)),
        ("status", json!("queued")),
        ("head_branch", json!("Master")),
        ("path", json!(".github/workflows/other.yml")),
        ("head_repository", json!({"full_name":"fork/demo"})),
    ] {
        let mut bad = payload.clone();
        bad["workflow_run"][field] = value;
        assert!(!send("workflow_run", &bad), "{field}");
    }
    assert!(!send(
        "push",
        &json!({"repository":repo,"ref":"refs/heads/master","after":"a".repeat(40)})
    ));
    assert!(!send(
        "check_run",
        &json!({"repository":repo,"action":"rerequested","check_run":{"head_sha":"a".repeat(40)}})
    ));
    let mut run = lunacy::model::Run::new(
        "demo",
        &"a".repeat(40),
        "legacy".into(),
        lunacy::model::Trigger::Manual,
        vec![],
    );
    run.id = "demo-1001-aaaaaaa".into();
    run.status = lunacy::model::RunStatus::Failure;
    lunacy::model::persist_run(&s.state_dir, &run).unwrap();
    for path in [
        "/api/projects/demo/trigger",
        "/api/projects/demo/deploy",
        "/api/runs/demo-1001-aaaaaaa/deploy",
        "/api/runs/demo-1001-aaaaaaa/retry",
    ] {
        let r = request(s.port, "POST", path, Some("tok"), None);
        assert_eq!(r.status, 409, "{path}: {}", r.body);
    }
    assert!(rx.try_recv().is_err());
}

#[test]
fn webhooks_pull_request_and_push_dispatch() {
    let s = start("");
    let secret = "hooksecret";
    {
        let mut guard = s.shared.lock().unwrap();
        guard.config.github = Some(lunacy::config::GithubCfg {
            mode: None,
            token: Some("x".into()),
            token_file: None,
            api_url: None,
            webhook_secret: None,
            webhook_secret_file: None,
            app: Some(lunacy::config::AppCfg {
                app_id: 1,
                private_key_path: None,
                private_key: Some("k".into()),
                installation_id: Some(1),
                webhook_secret: Some(secret.into()),
                webhook_secret_file: None,
            }),
        });
        guard.config.projects[0].watch_prs = false;
        guard.config.projects[0].deploy_refs = vec!["master".into(), "tags/v*".into()];
    }
    let (tx, rx) = std::sync::mpsc::channel();
    s.commands.lock().unwrap().insert("demo".into(), tx);

    let send_hook = |event: &str, body: &str| {
        let sig = api::signature_header(secret, body.as_bytes());
        request_with_headers(
            s.port,
            "POST",
            "/api/github/webhook",
            None,
            &[("X-Hub-Signature-256", &sig), ("X-GitHub-Event", event)],
            Some(body),
        )
    };

    let pr_body = r#"{
        "action": "opened",
        "repository": {"full_name": "teppyboy/demo"},
        "pull_request": {
            "number": 15,
            "title": "feat: pr webhook",
            "head": {
                "sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "ref": "feat/pr15",
                "repo": {"full_name": "TeppyBoy/Demo", "fork": false}
            },
            "base": {
                "sha": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "ref": "master",
                "repo": {"full_name": "teppyboy/demo", "fork": false}
            }
        }
    }"#;

    // watch_prs = false -> ignored.
    let r = send_hook("pull_request", pr_body);
    assert_eq!(r.status, 202, "{}", r.body);
    assert_eq!(json(&r.body)["queued"], false);

    // Enable watch_prs -> queued as PullRequest!
    s.shared.lock().unwrap().config.projects[0].watch_prs = true;
    let r = send_hook("pull_request", pr_body);
    assert_eq!(r.status, 202, "{}", r.body);
    assert_eq!(json(&r.body)["queued"], true);
    assert_eq!(json(&r.body)["pr_number"], 15);
    match rx.recv_timeout(Duration::from_secs(5)).expect("pr cmd") {
        Command::Trigger {
            sha,
            trigger,
            git_ref,
            pr,
            ..
        } => {
            assert_eq!(
                sha.as_deref(),
                Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
            );
            assert_eq!(trigger, lunacy::model::Trigger::PullRequest);
            assert_eq!(git_ref.as_deref(), Some("feat/pr15"));
            let pr = pr.expect("pr ctx");
            assert_eq!(pr.number, 15);
            assert_eq!(pr.title, "feat: pr webhook");
            assert_eq!(pr.base_ref, "master");
        }
        other => panic!("unexpected command: {other:?}"),
    }

    // pull_request closed -> ignored.
    let closed_body = pr_body.replace("\"opened\"", "\"closed\"");
    let r = send_hook("pull_request", &closed_body);
    assert_eq!(r.status, 202);
    assert_eq!(json(&r.body)["queued"], false);

    // push to refs/heads/master -> queued as Webhook!
    let push_master = r#"{
        "ref": "refs/heads/master",
        "after": "cccccccccccccccccccccccccccccccccccccccc",
        "repository": {"full_name": "teppyboy/demo"}
    }"#;
    let r = send_hook("push", push_master);
    assert_eq!(r.status, 202, "{}", r.body);
    assert_eq!(json(&r.body)["queued"], true);
    match rx
        .recv_timeout(Duration::from_secs(5))
        .expect("push master cmd")
    {
        Command::Trigger {
            sha,
            trigger,
            git_ref,
            pr,
            ..
        } => {
            assert_eq!(
                sha.as_deref(),
                Some("cccccccccccccccccccccccccccccccccccccccc")
            );
            assert_eq!(trigger, lunacy::model::Trigger::Webhook);
            assert_eq!(git_ref.as_deref(), Some("master"));
            assert!(pr.is_none());
        }
        other => panic!("unexpected command: {other:?}"),
    }

    // push to refs/tags/v1.2.3 (matches tags/v*) -> queued as Tag!
    let push_tag = r#"{
        "ref": "refs/tags/v1.2.3",
        "after": "dddddddddddddddddddddddddddddddddddddddd",
        "repository": {"full_name": "teppyboy/demo"}
    }"#;
    let r = send_hook("push", push_tag);
    assert_eq!(r.status, 202, "{}", r.body);
    assert_eq!(json(&r.body)["queued"], true);
    match rx
        .recv_timeout(Duration::from_secs(5))
        .expect("push tag cmd")
    {
        Command::Trigger {
            sha,
            trigger,
            git_ref,
            ..
        } => {
            assert_eq!(
                sha.as_deref(),
                Some("dddddddddddddddddddddddddddddddddddddddd")
            );
            assert_eq!(trigger, lunacy::model::Trigger::Tag);
            assert_eq!(git_ref.as_deref(), Some("tags/v1.2.3"));
        }
        other => panic!("unexpected command: {other:?}"),
    }

    // push to unmatched branch -> ignored.
    let push_other = r#"{
        "ref": "refs/heads/experimental",
        "after": "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
        "repository": {"full_name": "teppyboy/demo"}
    }"#;
    let r = send_hook("push", push_other);
    assert_eq!(r.status, 202);
    assert_eq!(json(&r.body)["queued"], false);

    // push deleted -> ignored.
    let push_deleted = r#"{
        "ref": "refs/heads/master",
        "after": "0000000000000000000000000000000000000000",
        "deleted": true,
        "repository": {"full_name": "teppyboy/demo"}
    }"#;
    let r = send_hook("push", push_deleted);
    assert_eq!(r.status, 202);
    assert_eq!(json(&r.body)["queued"], false);

    // Fork PRs and deleted-repo PRs MUST be ignored with 200 {"ignored": true, "reason": "fork pull request"}.
    let fork_cases = [
        // fork: true
        r#"{
            "action": "opened",
            "repository": {"full_name": "teppyboy/demo"},
            "pull_request": {
                "number": 16,
                "title": "evil fork",
                "head": {
                    "sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    "ref": "evil",
                    "repo": {"full_name": "attacker/demo", "fork": true}
                },
                "base": {
                    "sha": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                    "ref": "master",
                    "repo": {"full_name": "teppyboy/demo", "fork": false}
                }
            }
        }"#,
        // mismatched full_name even if fork=false
        r#"{
            "action": "synchronize",
            "repository": {"full_name": "teppyboy/demo"},
            "pull_request": {
                "number": 17,
                "title": "cross repo",
                "head": {
                    "sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    "ref": "feat/x",
                    "repo": {"full_name": "other/demo", "fork": false}
                },
                "base": {
                    "sha": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                    "ref": "master",
                    "repo": {"full_name": "teppyboy/demo", "fork": false}
                }
            }
        }"#,
        // deleted head repo (head.repo == null)
        r#"{
            "action": "opened",
            "repository": {"full_name": "teppyboy/demo"},
            "pull_request": {
                "number": 18,
                "title": "deleted repo",
                "head": {
                    "sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    "ref": "feat/deleted",
                    "repo": null
                },
                "base": {
                    "sha": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                    "ref": "master",
                    "repo": {"full_name": "teppyboy/demo", "fork": false}
                }
            }
        }"#,
    ];
    for payload in fork_cases {
        let r = send_hook("pull_request", payload);
        assert_eq!(r.status, 200, "{}", r.body);
        let v = json(&r.body);
        assert_eq!(v["ignored"], true, "{v}");
        assert_eq!(v["reason"], "fork pull request", "{v}");
    }

    // Malicious / invalid sha or ref in webhooks -> 400 and never queued.
    let bad_pr_sha = pr_body.replace(
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "--upload-pack=id",
    );
    assert_eq!(send_hook("pull_request", &bad_pr_sha).status, 400);

    let bad_pr_ref = pr_body.replace("feat/pr15", "--upload-pack=id");
    assert_eq!(send_hook("pull_request", &bad_pr_ref).status, 400);

    let bad_push_ref = r#"{
        "ref": "-bad-ref",
        "after": "cccccccccccccccccccccccccccccccccccccccc",
        "repository": {"full_name": "teppyboy/demo"}
    }"#;
    assert_eq!(send_hook("push", bad_push_ref).status, 400);

    let bad_push_sha = r#"{
        "ref": "refs/heads/master",
        "after": "not-a-hex-sha",
        "repository": {"full_name": "teppyboy/demo"}
    }"#;
    assert_eq!(send_hook("push", bad_push_sha).status, 400);

    let bad_check_run = r#"{
        "action": "rerequested",
        "repository": {"full_name": "teppyboy/demo"},
        "check_run": {"head_sha": "--exec=bad"}
    }"#;
    assert_eq!(send_hook("check_run", bad_check_run).status, 400);

    assert!(
        rx.try_recv().is_err(),
        "no fork or invalid webhook should ever queue a command"
    );
}

#[test]
fn percent_encoded_segments_and_input_validation() {
    let s = start("tok");
    // Add a project whose name contains a space (`my app`), matching `ui/src/net.rs::seg`.
    let mut spaced = project(&s.root);
    spaced.name = "my app".into();
    spaced.deploy = vec![shell_step("Deploy", "true")];
    {
        let mut guard = s.shared.lock().unwrap();
        guard.config.projects.push(spaced.clone());
        guard
            .projects
            .push(ProjectState::new_public(&spaced, &s.state_dir));
        guard.projects[1].upstream_sha = Some("1111111111111111111111111111111111111111".into());
    }
    let (tx, rx) = std::sync::mpsc::channel();
    s.commands.lock().unwrap().insert("my app".into(), tx);

    // Percent-encoded project lookup, runs list, and trigger.
    let r = request(s.port, "GET", "/api/projects/my%20app", Some("tok"), None);
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(json(&r.body)["name"], "my app");

    let run = lunacy::model::Run::new(
        "my app",
        "1111111111111111111111111111111111111111",
        "feat: spaced".into(),
        lunacy::model::Trigger::Manual,
        Vec::new(),
    );
    lunacy::model::persist_run(&s.state_dir, &run).unwrap();

    let r = request(
        s.port,
        "GET",
        "/api/projects/my%20app/runs",
        Some("tok"),
        None,
    );
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(json(&r.body).as_array().unwrap().len(), 1);

    let encoded_run_id = run.id.replace(' ', "%20");
    let r = request(
        s.port,
        "GET",
        &format!("/api/runs/{encoded_run_id}"),
        Some("tok"),
        None,
    );
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(json(&r.body)["id"], run.id);

    // Invalid trigger sha / ref -> 400.
    let r = request(
        s.port,
        "POST",
        "/api/projects/my%20app/trigger",
        Some("tok"),
        Some(r#"{"sha": "--upload-pack=id"}"#),
    );
    assert_eq!(r.status, 400, "{}", r.body);

    let r = request(
        s.port,
        "POST",
        "/api/projects/my%20app/trigger",
        Some("tok"),
        Some(r#"{"ref": "-bad-branch"}"#),
    );
    assert_eq!(r.status, 400, "{}", r.body);

    let r = request(
        s.port,
        "POST",
        "/api/projects/my%20app/deploy",
        Some("tok"),
        Some(r#"{"sha": "not-hex"}"#),
    );
    assert_eq!(r.status, 400, "{}", r.body);

    // Valid percent-encoded trigger succeeds.
    let r = request(
        s.port,
        "POST",
        "/api/projects/my%20app/trigger",
        Some("tok"),
        Some(r#"{"sha": "1111111111111111111111111111111111111111", "ref": "master"}"#),
    );
    assert_eq!(r.status, 202, "{}", r.body);
    assert!(rx.recv_timeout(Duration::from_secs(5)).is_ok());

    // Percent-encoded traversal segment -> 400.
    let r = request(s.port, "GET", "/api/projects/..%2Fetc", Some("tok"), None);
    assert_eq!(r.status, 400, "{}", r.body);
}

fn ws_connect(
    port: u16,
    bearer: Option<&str>,
) -> Result<
    tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>,
    Box<tungstenite::Error>,
> {
    use tungstenite::client::IntoClientRequest;
    let url = format!("ws://127.0.0.1:{port}/api/ws");
    let mut req = url.into_client_request().expect("ws request");
    if let Some(tok) = bearer {
        req.headers_mut().insert(
            "Authorization",
            format!("Bearer {tok}").parse().expect("auth header"),
        );
    }
    let (mut sock, _resp) = tungstenite::connect(req).map_err(Box::new)?;
    if let tungstenite::stream::MaybeTlsStream::Plain(ref tcp) = sock.get_ref() {
        let _ = tcp.set_read_timeout(Some(Duration::from_secs(5)));
    }
    let _ = &mut sock;
    Ok(sock)
}

fn ws_read_json(
    sock: &mut tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>,
) -> serde_json::Value {
    loop {
        match sock.read().expect("ws read") {
            tungstenite::Message::Text(t) => return json(&t),
            tungstenite::Message::Ping(p) => {
                sock.send(tungstenite::Message::Pong(p)).unwrap();
            }
            tungstenite::Message::Pong(_) => continue,
            other => panic!("unexpected ws message: {other:?}"),
        }
    }
}

fn ws_wait_for_type(
    sock: &mut tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>,
    want_type: &str,
) -> serde_json::Value {
    for _ in 0..20 {
        let msg = ws_read_json(sock);
        if msg["type"] == want_type {
            return msg;
        }
    }
    panic!("did not receive ws message of type {want_type:?}");
}

#[test]
fn orphaned_running_runs_can_be_cancelled_via_run_and_project_endpoints() {
    let s = start("tok");

    // 1. Persisted orphaned running run (no live worker running it).
    let mut orphan = lunacy::model::Run::new(
        "demo",
        "1111111111111111111111111111111111111111",
        "feat: orphaned run".into(),
        lunacy::model::Trigger::Manual,
        vec![lunacy::model::Step {
            phase: lunacy::model::Phase::Ci,
            name: "Test".into(),
            status: lunacy::model::StepStatus::Running,
            duration_ms: None,
            exit_code: None,
            kind: StepKind::Act,
            substeps: vec![lunacy::model::Substep {
                job: "ci".into(),
                job_id: "ci".into(),
                name: "Run".into(),
                status: lunacy::model::StepStatus::Running,
                duration_ms: None,
            }],
        }],
    );
    orphan.id = "demo-1000-1111111".into();
    lunacy::model::persist_run(&s.state_dir, &orphan).unwrap();
    let log_path = lunacy::model::run_log_path(&s.state_dir, "demo", &orphan.id, 0);
    std::fs::create_dir_all(log_path.parent().unwrap()).unwrap();
    std::fs::write(&log_path, "still going...\n").unwrap();

    // Connect a WS client subscribed to this orphaned run & its step 0 log to observe live reconciliation events.
    let mut ws = ws_connect(s.port, Some("tok")).expect("ws connect");
    assert_eq!(ws_read_json(&mut ws)["type"], "auth_ok");
    assert_eq!(ws_read_json(&mut ws)["type"], "snapshot");
    ws.send(tungstenite::Message::Text(
        serde_json::json!({"type": "subscribe_run", "run_id": orphan.id})
            .to_string()
            .into(),
    ))
    .unwrap();
    let initial = ws_read_json(&mut ws);
    assert_eq!(initial["type"], "run_updated");
    assert_eq!(initial["run"]["status"], "running");

    ws.send(tungstenite::Message::Text(
        serde_json::json!({"type": "subscribe_log", "run_id": orphan.id, "step": 0})
            .to_string()
            .into(),
    ))
    .unwrap();
    let initial_log = ws_read_json(&mut ws);
    assert_eq!(initial_log["type"], "log_snapshot");
    assert_eq!(initial_log["text"], "still going...\n");

    // Cancel via POST /api/runs/{id}/cancel -> 202 orphaned=true, cancelled=true.
    let r = request(
        s.port,
        "POST",
        &format!("/api/runs/{}/cancel", orphan.id),
        Some("tok"),
        None,
    );
    assert_eq!(r.status, 202, "{}", r.body);
    let v = json(&r.body);
    assert_eq!(v["cancelling"], true);
    assert_eq!(v["cancelled"], true);
    assert_eq!(v["orphaned"], true);
    assert_eq!(v["run_id"], orphan.id);
    assert_eq!(v["project"], "demo");

    // Disk state & log updated.
    let on_disk = lunacy::model::read_run(&s.state_dir, &orphan.id).expect("run");
    assert_eq!(on_disk.status, lunacy::model::RunStatus::Cancelled);
    assert!(on_disk.finished_at.is_some());
    assert_eq!(
        on_disk.steps[0].status,
        lunacy::model::StepStatus::Cancelled
    );
    assert_eq!(
        on_disk.steps[0].substeps[0].status,
        lunacy::model::StepStatus::Cancelled
    );
    let log_text = std::fs::read_to_string(&log_path).unwrap();
    assert!(log_text.contains("[lunacy] cancelled;"), "{log_text}");

    // WS received log_chunk with cancellation footer, cancelled run_updated, and projects_updated.
    let mut saw_log_chunk = false;
    let mut saw_run_cancelled = false;
    let mut saw_projects_updated = false;
    for _ in 0..6 {
        let msg = ws_read_json(&mut ws);
        if msg["type"] == "log_chunk"
            && msg["run_id"] == orphan.id
            && msg["step"] == 0
            && msg["chunk"]
                .as_str()
                .is_some_and(|c| c.contains("[lunacy] cancelled;"))
        {
            assert_eq!(msg["offset"].as_u64(), Some(log_text.len() as u64));
            saw_log_chunk = true;
        }
        if msg["type"] == "run_updated" && msg["run"]["status"] == "cancelled" {
            saw_run_cancelled = true;
        }
        if msg["type"] == "projects_updated" {
            saw_projects_updated = true;
        }
        if saw_log_chunk && saw_run_cancelled && saw_projects_updated {
            break;
        }
    }
    assert!(saw_log_chunk, "expected WS log_chunk with cancel footer");
    assert!(saw_run_cancelled, "expected WS run_updated(cancelled)");
    assert!(saw_projects_updated, "expected WS projects_updated");

    // Second cancel of the same run now returns 409.
    let r = request(
        s.port,
        "POST",
        &format!("/api/runs/{}/cancel", orphan.id),
        Some("tok"),
        None,
    );
    assert_eq!(r.status, 409, "{}", r.body);

    // 2. Orphaned runs cancelled via POST /api/projects/{name}/cancel.
    let mut orphan2 = lunacy::model::Run::new(
        "demo",
        "2222222222222222222222222222222222222222",
        "feat: orphan 2".into(),
        lunacy::model::Trigger::Manual,
        Vec::new(),
    );
    orphan2.id = "demo-2000-2222222".into();
    let mut orphan3 = lunacy::model::Run::new(
        "demo",
        "3333333333333333333333333333333333333333",
        "feat: orphan 3".into(),
        lunacy::model::Trigger::Manual,
        Vec::new(),
    );
    orphan3.id = "demo-3000-3333333".into();
    lunacy::model::persist_run(&s.state_dir, &orphan2).unwrap();
    lunacy::model::persist_run(&s.state_dir, &orphan3).unwrap();
    s.shared.lock().unwrap().projects[0].last_run = Some(orphan3.clone());

    let r = request(
        s.port,
        "POST",
        "/api/projects/demo/cancel",
        Some("tok"),
        None,
    );
    assert_eq!(r.status, 202, "{}", r.body);
    let v = json(&r.body);
    assert_eq!(v["cancelling"], true);
    assert_eq!(v["cancelled"], true);
    assert_eq!(v["orphaned"], true);
    assert_eq!(v["project"], "demo");
    assert_eq!(
        lunacy::model::read_run(&s.state_dir, &orphan2.id)
            .unwrap()
            .status,
        lunacy::model::RunStatus::Cancelled
    );
    assert_eq!(
        lunacy::model::read_run(&s.state_dir, &orphan3.id)
            .unwrap()
            .status,
        lunacy::model::RunStatus::Cancelled
    );
    assert_eq!(
        s.shared.lock().unwrap().projects[0]
            .last_run
            .as_ref()
            .unwrap()
            .status,
        lunacy::model::RunStatus::Cancelled
    );

    // No running runs left -> 409.
    let r = request(
        s.port,
        "POST",
        "/api/projects/demo/cancel",
        Some("tok"),
        None,
    );
    assert_eq!(r.status, 409, "{}", r.body);
}

#[test]
fn webhook_standalone_secret_ping_case_insensitive_poll_mode_and_system_stats() {
    let s = start("");
    let secret = "standalone-secret";
    {
        let mut guard = s.shared.lock().unwrap();
        guard.config.server.as_mut().unwrap().public_url = Some("https://ci.example.com/".into());
        // No github.app — standalone github.webhook_secret only!
        guard.config.github = Some(lunacy::config::GithubCfg {
            mode: None,
            token: None,
            token_file: None,
            api_url: None,
            webhook_secret: Some(secret.into()),
            webhook_secret_file: None,
            app: None,
        });
        guard.config.projects[0].watch_prs = true;
    }
    let (tx, rx) = std::sync::mpsc::channel();
    s.commands.lock().unwrap().insert("demo".into(), tx);

    // GET /api/system exposes webhook configuration & initial zero deliveries.
    let sys = json(&request(s.port, "GET", "/api/system", None, None).body);
    assert_eq!(sys["webhook"]["configured"], true);
    assert_eq!(
        sys["webhook"]["endpoint"],
        "https://ci.example.com/api/github/webhook"
    );
    assert_eq!(sys["webhook"]["deliveries"], 0);

    // Subscribe WS to verify webhook_received broadcasts.
    let mut ws = ws_connect(s.port, None).expect("ws connect");
    assert_eq!(ws_read_json(&mut ws)["type"], "auth_ok");
    assert_eq!(ws_read_json(&mut ws)["type"], "snapshot");

    let send_hook = |event: &str, delivery: &str, body: &str| {
        let sig = api::signature_header(secret, body.as_bytes());
        request_with_headers(
            s.port,
            "POST",
            "/api/github/webhook",
            None,
            &[
                ("X-Hub-Signature-256", &sig),
                ("X-GitHub-Event", event),
                ("X-GitHub-Delivery", delivery),
            ],
            Some(body),
        )
    };

    // 1. Ping event -> 200 {"ok": true, "pong": true, "zen": ...}.
    let ping_body =
        r#"{"zen": "Keep it logically awesome.", "repository": {"full_name": "TeppyBoy/Demo"}}"#;
    let r = send_hook("ping", "delivery-1", ping_body);
    assert_eq!(r.status, 200, "{}", r.body);
    let v = json(&r.body);
    assert_eq!(v["ok"], true);
    assert_eq!(v["pong"], true);
    assert_eq!(v["zen"], "Keep it logically awesome.");

    let ws_ev = ws_wait_for_type(&mut ws, "webhook_received");
    assert_eq!(ws_ev["event"], "ping");
    assert_eq!(ws_ev["repo"], "TeppyBoy/Demo");
    assert_eq!(ws_ev["delivery_id"], "delivery-1");
    assert_eq!(ws_ev["outcome"], "pong");
    assert_eq!(ws_ev["queued"], false);
    assert!(ws_ev["received_at"]
        .as_str()
        .is_some_and(|s| s.ends_with('Z')));

    let sys = json(&request(s.port, "GET", "/api/system", None, None).body);
    assert_eq!(sys["webhook"]["deliveries"], 1);
    assert_eq!(sys["webhook"]["last_event"], "ping");
    assert_eq!(sys["webhook"]["last_repo"], "TeppyBoy/Demo");
    assert_eq!(sys["webhook"]["last_delivery_id"], "delivery-1");
    assert_eq!(sys["webhook"]["last_outcome"], "pong");

    // 2. Push with different casing in repository.full_name still matches!
    let push_body = r#"{
        "ref": "refs/heads/master",
        "after": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "repository": {"full_name": "TePpYbOy/DeMo"}
    }"#;
    let r = send_hook("push", "delivery-2", push_body);
    assert_eq!(r.status, 202, "{}", r.body);
    assert_eq!(json(&r.body)["queued"], true);
    assert!(rx.recv_timeout(Duration::from_secs(5)).is_ok());

    let ws_ev = ws_wait_for_type(&mut ws, "webhook_received");
    assert_eq!(ws_ev["event"], "push");
    assert_eq!(ws_ev["delivery_id"], "delivery-2");
    assert_eq!(ws_ev["outcome"], "queued master for demo");
    assert_eq!(ws_ev["queued"], true);

    // 3. check_run rerequested with different casing still matches!
    let check_body = r#"{
        "action": "rerequested",
        "repository": {"full_name": "TEPPYBOY/DEMO"},
        "check_run": {"head_sha": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}
    }"#;
    let r = send_hook("check_run", "delivery-3", check_body);
    assert_eq!(r.status, 202, "{}", r.body);
    assert_eq!(json(&r.body)["queued"], true);
    assert!(rx.recv_timeout(Duration::from_secs(5)).is_ok());

    // 4. Switch project to TriggerMode::Poll -> push and pull_request return "poll-only mode".
    s.shared.lock().unwrap().config.projects[0].trigger_mode =
        Some(lunacy::config::TriggerMode::Poll);

    let checks = json(&request(s.port, "GET", "/api/deploy/checks", None, None).body);
    assert_eq!(checks["projects"][0]["trigger_mode"], "poll");

    let r = send_hook("push", "delivery-4", push_body);
    assert_eq!(r.status, 202, "{}", r.body);
    let v = json(&r.body);
    assert_eq!(v["queued"], false);
    assert_eq!(v["reason"], "poll-only mode");

    let pr_body = r#"{
        "action": "opened",
        "repository": {"full_name": "teppyboy/demo"},
        "pull_request": {
            "number": 9,
            "title": "poll only pr",
            "head": {
                "sha": "cccccccccccccccccccccccccccccccccccccccc",
                "ref": "feat/poll",
                "repo": {"full_name": "teppyboy/demo", "fork": false}
            },
            "base": {
                "sha": "dddddddddddddddddddddddddddddddddddddddd",
                "ref": "master",
                "repo": {"full_name": "teppyboy/demo", "fork": false}
            }
        }
    }"#;
    let r = send_hook("pull_request", "delivery-5", pr_body);
    assert_eq!(r.status, 202, "{}", r.body);
    let v = json(&r.body);
    assert_eq!(v["queued"], false);
    assert_eq!(v["reason"], "poll-only mode");
    assert!(rx.try_recv().is_err());
}

#[test]
fn websocket_guest_filters_events_and_rechecks_live_permissions() {
    use serde_json::json;
    let (s, mut public, private) = guest_server();
    let auth = |token: &str| {
        let mut ws = ws_connect(s.port, None).unwrap();
        ws.send(tungstenite::Message::Text(
            json!({"type":"auth","token":token}).to_string().into(),
        ))
        .unwrap();
        ws
    };
    assert_eq!(ws_read_json(&mut auth("wrong"))["type"], "auth_error");
    let mut admin = auth("operator");
    assert_eq!(ws_read_json(&mut admin)["type"], "auth_ok");
    assert_eq!(
        ws_read_json(&mut admin)["projects"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let mut ws = auth("");
    let ok = ws_read_json(&mut ws);
    assert_eq!(ok["type"], "auth_ok");
    assert_eq!(ok["guest"], true);
    let snapshot = ws_read_json(&mut ws);
    only_keys(&snapshot, &["type", "version", "projects"]);
    assert_eq!(snapshot["type"], "snapshot");
    assert_eq!(
        snapshot["projects"],
        json(&request(s.port, "GET", "/api/projects", None, None).body)
    );
    let subscribe =
        |ws: &mut tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>,
         kind: &str,
         id: &str| {
            let mut frame = json!({"type":kind,"run_id":id});
            if kind == "subscribe_log" {
                frame["step"] = json!(0);
            }
            ws.send(tungstenite::Message::Text(frame.to_string().into()))
                .unwrap();
            ws_read_json(ws)
        };
    for kind in ["subscribe_run", "subscribe_log"] {
        let denied = |msg: &mut serde_json::Value| {
            msg.as_object_mut().unwrap().remove("run_id");
            assert!(
                matches!(
                    msg["type"].as_str(),
                    Some("run_not_found" | "log_snapshot" | "log_not_found")
                ),
                "{msg}"
            );
            assert!(!msg.to_string().contains("sensitive"));
            if msg["type"] == "log_snapshot" {
                assert_eq!(msg["text"], "");
                assert_eq!(msg["offset"], 0);
            }
        };
        let mut unknown = subscribe(&mut ws, kind, "unknown");
        denied(&mut unknown);
        let mut hidden = subscribe(&mut ws, kind, &private.id);
        denied(&mut hidden);
        assert_eq!(hidden, unknown);
        if kind == "subscribe_log" {
            let mut disabled = subscribe(&mut ws, kind, &public.id);
            denied(&mut disabled);
            assert_eq!(disabled, unknown);
        }
    }
    let initial = subscribe(&mut ws, "subscribe_run", &public.id);
    assert_eq!(initial["type"], "run_updated");
    assert_guest_run(&initial["run"], &public.id);
    for share in [true, false] {
        s.shared.lock().unwrap().config.projects[0].public_commits = share;
        let snapshot = ws_read_json(&mut ws);
        let update = ws_read_json(&mut ws);
        assert_eq!(
            snapshot["projects"][0]["last_run"]["subject"].as_str(),
            share.then_some(public.subject.as_str())
        );
        assert_eq!(
            update["run"]["sha"].as_str(),
            share.then_some(public.sha.as_str())
        );
    }
    let hub = s.shared.lock().unwrap().ws.clone();
    // A guest sees only changes to its public snapshot, never operator broadcasts.
    hub.emit_config_updated();
    hub.emit_webhook_received(
        "push",
        Some("sensitive repo".into()),
        None,
        "queued",
        "now",
        true,
    );
    hub.emit_run_updated(&private);
    hub.emit_log_chunk(&public.id, 0, "sensitive disabled", 50);
    public.status = lunacy::model::RunStatus::Success;
    lunacy::model::persist_run(&s.state_dir, &public).unwrap();
    s.shared.lock().unwrap().projects[0].last_run = Some(public.clone());
    hub.emit_run_updated(&public);
    let refresh = ws_read_json(&mut ws);
    assert_eq!(refresh["type"], "projects_updated");
    assert_eq!(refresh["projects"][0]["last_run"]["status"], "success");
    let update = ws_read_json(&mut ws);
    only_keys(&update, &["type", "run"]);
    assert_eq!(update["type"], "run_updated");
    assert_guest_run(&update["run"], &public.id);
    assert_eq!(update["run"]["status"], "success");
    s.shared.lock().unwrap().config.projects[0].public_logs = true;
    let refresh = ws_read_json(&mut ws);
    assert_eq!(refresh["projects"][0]["public_logs"], true);
    let log = subscribe(&mut ws, "subscribe_log", &public.id);
    only_keys(&log, &["type", "run_id", "step", "tail", "offset", "text"]);
    assert_eq!(log["type"], "log_snapshot");
    assert_eq!(log["text"], "historical output\n");
    hub.emit_log_chunk(&private.id, 0, "sensitive output", 50);
    let path = lunacy::model::run_log_path(&s.state_dir, &public.project, &public.id, 0);
    std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"live\n")
        .unwrap();
    hub.emit_log_chunk(&public.id, 0, "live\n", 23);
    let chunk = ws_read_json(&mut ws);
    only_keys(&chunk, &["type", "run_id", "step", "chunk", "offset"]);
    assert_eq!(chunk["type"], "log_chunk");
    assert_eq!(chunk["chunk"], "live\n");
    s.shared.lock().unwrap().config.projects[0].public_logs = false;
    std::fs::write(path, "sensitive revoked").unwrap();
    hub.emit_log_chunk(&public.id, 0, "sensitive revoked", 50);
    assert_eq!(ws_read_json(&mut ws)["projects"][0]["public_logs"], false);
    assert_eq!(ws_read_json(&mut ws)["type"], "run_not_found");
    s.shared.lock().unwrap().config.projects[0].public = false;
    hub.emit_run_updated(&public);
    hub.emit_projects_updated();
    let refresh = ws_read_json(&mut ws);
    assert_eq!(refresh["type"], "projects_updated");
    assert_eq!(refresh["projects"], json!([]));
    assert_eq!(ws_read_json(&mut ws)["type"], "run_not_found");
    assert_eq!(
        subscribe(&mut ws, "subscribe_run", &public.id)["type"],
        "run_not_found"
    );
    s.shared
        .lock()
        .unwrap()
        .config
        .server
        .as_mut()
        .unwrap()
        .guest_mode = false;
    hub.emit_config_updated();
    assert_eq!(ws_read_json(&mut ws)["type"], "auth_error");
    assert_eq!(ws_read_json(&mut auth(""))["type"], "auth_error");
}

#[test]
fn websocket_auth_subscriptions_and_live_events() {
    let s = start("ws-secret");

    // 1. Invalid Authorization header -> HTTP 401 rejected before upgrade!
    match ws_connect(s.port, Some("wrong-token")) {
        Err(err) => match *err {
            tungstenite::Error::Http(resp) => {
                assert_eq!(resp.status().as_u16(), 401);
            }
            other => panic!("expected HTTP 401 rejection, got {other:?}"),
        },
        other => panic!("expected HTTP 401 rejection, got {other:?}"),
    }

    // 2. No Authorization header -> upgrade succeeds, wrong first-frame auth gets auth_error + close 4001.
    let mut bad_ws = ws_connect(s.port, None).expect("upgrade for first-frame auth");
    bad_ws
        .send(tungstenite::Message::Text(
            serde_json::json!({"type": "auth", "token": "bad"})
                .to_string()
                .into(),
        ))
        .unwrap();
    let err_msg = ws_read_json(&mut bad_ws);
    assert_eq!(err_msg["type"], "auth_error");
    assert_eq!(err_msg["error"], "unauthorized");
    match bad_ws.read().expect("close frame") {
        tungstenite::Message::Close(Some(frame)) => {
            assert_eq!(u16::from(frame.code), 4001);
        }
        other => panic!("expected close 4001, got {other:?}"),
    }

    // 3. No Authorization header -> non-auth first frame gets auth_error + close 4001.
    let mut non_auth_ws = ws_connect(s.port, None).expect("upgrade");
    non_auth_ws
        .send(tungstenite::Message::Text(
            serde_json::json!({"type": "ping"}).to_string().into(),
        ))
        .unwrap();
    assert_eq!(ws_read_json(&mut non_auth_ws)["type"], "auth_error");
    match non_auth_ws.read().expect("close frame") {
        tungstenite::Message::Close(Some(frame)) => {
            assert_eq!(u16::from(frame.code), 4001);
        }
        other => panic!("expected close 4001, got {other:?}"),
    }

    // 4. First-frame auth with valid token -> auth_ok + snapshot.
    let mut ws1 = ws_connect(s.port, None).expect("upgrade");
    ws1.send(tungstenite::Message::Text(
        serde_json::json!({"type": "auth", "token": "ws-secret"})
            .to_string()
            .into(),
    ))
    .unwrap();
    let auth_ok = ws_read_json(&mut ws1);
    assert_eq!(auth_ok["type"], "auth_ok");
    assert_eq!(auth_ok["version"], lunacy::VERSION);
    let snap = ws_read_json(&mut ws1);
    assert_eq!(snap["type"], "snapshot");
    assert_eq!(snap["version"], lunacy::VERSION);
    assert_eq!(snap["projects"][0]["name"], "demo");

    // 5. Header auth with valid token -> immediate auth_ok + snapshot without sending auth frame.
    let mut ws2 = ws_connect(s.port, Some("ws-secret")).expect("header auth connect");
    assert_eq!(ws_read_json(&mut ws2)["type"], "auth_ok");
    assert_eq!(ws_read_json(&mut ws2)["type"], "snapshot");

    // Ping / pong.
    ws1.send(tungstenite::Message::Text(
        serde_json::json!({"type": "ping"}).to_string().into(),
    ))
    .unwrap();
    assert_eq!(ws_read_json(&mut ws1)["type"], "pong");

    // 6. subscribe_run + live run_updated + subscribe_log + log_snapshot + live log_chunk.
    let mut run = lunacy::model::Run::new(
        "demo",
        "1234567890abcdef1234567890abcdef12345678",
        "feat: ws test".into(),
        lunacy::model::Trigger::Manual,
        vec![lunacy::model::Step {
            phase: lunacy::model::Phase::Ci,
            name: "Test".into(),
            status: lunacy::model::StepStatus::Running,
            duration_ms: None,
            exit_code: None,
            kind: StepKind::Shell,
            substeps: Vec::new(),
        }],
    );
    run.id = "demo-5000-1234567".into();
    lunacy::model::persist_run(&s.state_dir, &run).unwrap();
    let log_path = lunacy::model::run_log_path(&s.state_dir, "demo", &run.id, 0);
    std::fs::create_dir_all(log_path.parent().unwrap()).unwrap();
    std::fs::write(&log_path, "alpha\nbeta\ngamma\n").unwrap();

    ws1.send(tungstenite::Message::Text(
        serde_json::json!({"type": "subscribe_run", "run_id": run.id})
            .to_string()
            .into(),
    ))
    .unwrap();
    let got_run = ws_read_json(&mut ws1);
    assert_eq!(got_run["type"], "run_updated");
    assert_eq!(got_run["run"]["id"], run.id);
    assert_eq!(got_run["run"]["status"], "running");

    // Live run_updated reaches subscribed ws1.
    run.status = lunacy::model::RunStatus::Success;
    run.steps[0].status = lunacy::model::StepStatus::Success;
    let hub = s.shared.lock().unwrap().ws.clone();
    hub.emit_run_updated(&run);
    let live_run = ws_wait_for_type(&mut ws1, "run_updated");
    assert_eq!(live_run["run"]["status"], "success");

    // subscribe_log with tail=2 -> log_snapshot with last 2 lines + exact byte offset.
    ws1.send(tungstenite::Message::Text(
        serde_json::json!({
            "type": "subscribe_log",
            "run_id": run.id,
            "step": 0,
            "tail": 2
        })
        .to_string()
        .into(),
    ))
    .unwrap();
    let log_snap = ws_read_json(&mut ws1);
    assert_eq!(log_snap["type"], "log_snapshot");
    assert_eq!(log_snap["run_id"], run.id);
    assert_eq!(log_snap["step"], 0);
    assert_eq!(log_snap["tail"], 2);
    assert_eq!(log_snap["text"], "beta\ngamma\n");
    let snap_offset = log_snap["offset"].as_u64().expect("offset");
    assert_eq!(snap_offset, "alpha\nbeta\ngamma\n".len() as u64);

    // Emit a chunk for another step (must NOT be forwarded) and for step 0 (MUST be forwarded).
    hub.emit_log_chunk(&run.id, 1, "wrong-step\n", 11);
    hub.emit_log_chunk(&run.id, 0, "delta\n", snap_offset + 6);
    let chunk_msg = ws_read_json(&mut ws1);
    assert_eq!(chunk_msg["type"], "log_chunk");
    assert_eq!(chunk_msg["run_id"], run.id);
    assert_eq!(chunk_msg["step"], 0);
    assert_eq!(chunk_msg["chunk"], "delta\n");
    assert_eq!(chunk_msg["offset"], snap_offset + 6);

    // 7. PUT /api/config broadcasts config_updated + projects_updated to connected clients!
    let mut cfg_doc = json(&request(s.port, "GET", "/api/config", Some("ws-secret"), None).body);
    cfg_doc["general"]["poll_interval"] = serde_json::json!(123);
    let r = request(
        s.port,
        "PUT",
        "/api/config",
        Some("ws-secret"),
        Some(&cfg_doc.to_string()),
    );
    assert_eq!(r.status, 200, "{}", r.body);

    let mut saw_cfg = false;
    let mut saw_proj = false;
    for _ in 0..4 {
        let msg = ws_read_json(&mut ws2);
        if msg["type"] == "config_updated" {
            saw_cfg = true;
        }
        if msg["type"] == "projects_updated" {
            saw_proj = true;
        }
        if saw_cfg && saw_proj {
            break;
        }
    }
    assert!(saw_cfg, "expected config_updated on ws2");
    assert!(saw_proj, "expected projects_updated on ws2");
}

#[test]
fn webhook_mode_derives_github_repo_from_git_remote_and_allows_manual_trigger_without_upstream() {
    let s = start("tok");
    let secret = "derived-secret";

    // Create a local git repo with a GitHub origin remote.
    let repo = s.root.join("derived-repo");
    std::fs::create_dir_all(&repo).unwrap();
    let run_git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(args)
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init", "-b", "master"]);
    run_git(&[
        "remote",
        "add",
        "origin",
        "https://github.com/teppyboy/derived-demo.git",
    ]);

    // Configure webhook-only project with github_repo = None (must derive from git remote!).
    let mut derived = project(&s.root);
    derived.name = "derived".into();
    derived.repo_path = repo.clone();
    derived.github_repo = None;
    derived.trigger_mode = Some(lunacy::config::TriggerMode::Webhook);
    derived.poll_interval = Some(0);
    {
        let mut guard = s.shared.lock().unwrap();
        guard.config.github = Some(lunacy::config::GithubCfg {
            mode: None,
            token: None,
            token_file: None,
            api_url: None,
            webhook_secret: Some(secret.into()),
            webhook_secret_file: None,
            app: None,
        });
        guard.config.projects = vec![derived.clone()];
        guard.projects = vec![ProjectState::new_public(&derived, &s.state_dir)];
    }
    let (tx, rx) = std::sync::mpsc::channel();
    s.commands.lock().unwrap().insert("derived".into(), tx);

    // ProjectState::new_public resolved github_repo upfront without any prior poll.
    let p_reply = request(s.port, "GET", "/api/projects/derived", Some("tok"), None);
    assert_eq!(p_reply.status, 200, "{}", p_reply.body);
    let p_json = json(&p_reply.body);
    assert_eq!(p_json["github_repo"], "teppyboy/derived-demo");
    assert!(p_json["upstream_sha"].is_null());

    // Push webhook matches derived github_repo immediately!
    let push_body = r#"{
        "ref": "refs/heads/master",
        "after": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "repository": {"full_name": "teppyboy/derived-demo"}
    }"#;
    let sig = api::signature_header(secret, push_body.as_bytes());
    let r = request_with_headers(
        s.port,
        "POST",
        "/api/github/webhook",
        None,
        &[
            ("X-Hub-Signature-256", &sig),
            ("X-GitHub-Event", "push"),
            ("X-GitHub-Delivery", "derived-1"),
        ],
        Some(push_body),
    );
    assert_eq!(r.status, 202, "{}", r.body);
    assert_eq!(json(&r.body)["queued"], true);
    assert!(rx.recv_timeout(Duration::from_secs(5)).is_ok());

    // Even if in-memory ProjectState.github_repo is None, handle_webhook falls back to resolve_github_repo.
    s.shared.lock().unwrap().projects[0].github_repo = None;
    let r = request_with_headers(
        s.port,
        "POST",
        "/api/github/webhook",
        None,
        &[("X-Hub-Signature-256", &sig), ("X-GitHub-Event", "push")],
        Some(push_body),
    );
    assert_eq!(r.status, 202, "{}", r.body);
    assert_eq!(json(&r.body)["queued"], true);
    assert!(rx.recv_timeout(Duration::from_secs(5)).is_ok());

    // PUT /api/config also resolves github_repo upfront for existing projects with github_repo = None.
    let cfg_doc = json(&request(s.port, "GET", "/api/config", Some("tok"), None).body);
    let r = request(
        s.port,
        "PUT",
        "/api/config",
        Some("tok"),
        Some(&cfg_doc.to_string()),
    );
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        s.shared.lock().unwrap().projects[0].github_repo.as_deref(),
        Some("teppyboy/derived-demo")
    );

    // Manual "Run now" (POST /api/projects/derived/trigger with {"force": true}) succeeds (202)
    // even when upstream_sha is None (fresh webhook-only project).
    assert!(s.shared.lock().unwrap().projects[0].upstream_sha.is_none());
    let r = request(
        s.port,
        "POST",
        "/api/projects/derived/trigger",
        Some("tok"),
        Some(r#"{"force": true}"#),
    );
    assert_eq!(r.status, 202, "{}", r.body);
    assert_eq!(json(&r.body)["queued"], true);
    let trigger_cmd = loop {
        match rx.recv_timeout(Duration::from_secs(5)).expect("manual cmd") {
            Command::Reload => continue,
            other => break other,
        }
    };
    match trigger_cmd {
        Command::Trigger {
            sha,
            force,
            trigger,
            ..
        } => {
            assert_eq!(sha, None);
            assert!(force);
            assert_eq!(trigger, lunacy::model::Trigger::Manual);
        }
        other => panic!("unexpected command: {other:?}"),
    }

    // Still returns 409 when project is already running.
    s.shared.lock().unwrap().projects[0].running = true;
    let r = request(
        s.port,
        "POST",
        "/api/projects/derived/trigger",
        Some("tok"),
        Some(r#"{"force": true}"#),
    );
    assert_eq!(r.status, 409, "{}", r.body);
}

#[test]
fn websocket_invalid_run_id_traversal_run_not_found_and_token_rotation() {
    let s = start("old-token");

    let mut ws = ws_connect(s.port, Some("old-token")).expect("ws connect");
    assert_eq!(ws_read_json(&mut ws)["type"], "auth_ok");
    assert_eq!(ws_read_json(&mut ws)["type"], "snapshot");

    // 1. Traversal / invalid run_id in subscribe_run returns run_not_found without touching disk.
    for bad_id in ["../etc/passwd", "a/b", "a\\b", "..", ".", ""] {
        ws.send(tungstenite::Message::Text(
            serde_json::json!({"type": "subscribe_run", "run_id": bad_id})
                .to_string()
                .into(),
        ))
        .unwrap();
        let msg = ws_read_json(&mut ws);
        assert_eq!(msg["type"], "run_not_found", "bad_id={bad_id:?} msg={msg}");
        assert_eq!(msg["run_id"], bad_id);
    }

    // 2. Unknown but syntactically valid run_id also sends run_not_found.
    ws.send(tungstenite::Message::Text(
        serde_json::json!({"type": "subscribe_run", "run_id": "demo-999999-abcdef0"})
            .to_string()
            .into(),
    ))
    .unwrap();
    let msg = ws_read_json(&mut ws);
    assert_eq!(msg["type"], "run_not_found");
    assert_eq!(msg["run_id"], "demo-999999-abcdef0");

    // 3. Traversal run_id in subscribe_log returns empty log_snapshot with offset 0.
    ws.send(tungstenite::Message::Text(
        serde_json::json!({"type": "subscribe_log", "run_id": "../../etc/passwd", "step": 0})
            .to_string()
            .into(),
    ))
    .unwrap();
    let log_msg = ws_read_json(&mut ws);
    assert_eq!(log_msg["type"], "log_snapshot");
    assert_eq!(log_msg["text"], "");
    assert_eq!(log_msg["offset"], 0);

    // 4. Token rotation via PUT /api/config closes stale WS connections with auth_error + 4001.
    let mut cfg_doc = json(&request(s.port, "GET", "/api/config", Some("old-token"), None).body);
    cfg_doc["server"]["token"] = serde_json::json!("new-rotated-token");
    let r = request(
        s.port,
        "PUT",
        "/api/config",
        Some("old-token"),
        Some(&cfg_doc.to_string()),
    );
    assert_eq!(r.status, 200, "{}", r.body);

    let err_msg = ws_read_json(&mut ws);
    assert_eq!(err_msg["type"], "auth_error");
    assert_eq!(err_msg["error"], "unauthorized");
    match ws.read().expect("close frame") {
        tungstenite::Message::Close(Some(frame)) => {
            assert_eq!(u16::from(frame.code), 4001);
        }
        other => panic!("expected close 4001 after token rotation, got {other:?}"),
    }

    // New connections with the rotated token succeed.
    let mut ws_new = ws_connect(s.port, Some("new-rotated-token")).expect("ws with new token");
    assert_eq!(ws_read_json(&mut ws_new)["type"], "auth_ok");
    assert_eq!(ws_read_json(&mut ws_new)["type"], "snapshot");
}

#[test]
fn cancel_project_scans_beyond_20_runs_for_orphaned_running_run() {
    let s = start("tok");

    // Create 1 old orphaned running run + 25 newer completed runs (>20 cap).
    let mut old_orphan = lunacy::model::Run::new(
        "demo",
        "0000000000000000000000000000000000000001",
        "old orphan".into(),
        lunacy::model::Trigger::Manual,
        Vec::new(),
    );
    old_orphan.id = "demo-1000-0000001".into();
    old_orphan.status = lunacy::model::RunStatus::Running;
    lunacy::model::persist_run(&s.state_dir, &old_orphan).unwrap();

    for i in 0..25u64 {
        let mut done = lunacy::model::Run::new(
            "demo",
            "1111111111111111111111111111111111111111",
            format!("done {i}"),
            lunacy::model::Trigger::Manual,
            Vec::new(),
        );
        done.id = format!("demo-{:04}-1111111", 2000 + i);
        done.status = lunacy::model::RunStatus::Success;
        done.finished_at = Some(done.started_at);
        lunacy::model::persist_run(&s.state_dir, &done).unwrap();
    }

    let r = request(
        s.port,
        "POST",
        "/api/projects/demo/cancel",
        Some("tok"),
        None,
    );
    assert_eq!(r.status, 202, "{}", r.body);
    let v = json(&r.body);
    assert_eq!(v["orphaned"], true);
    assert_eq!(v["cancelled"], true);
    assert_eq!(v["run_id"], old_orphan.id);
    assert_eq!(
        lunacy::model::read_run(&s.state_dir, &old_orphan.id)
            .unwrap()
            .status,
        lunacy::model::RunStatus::Cancelled
    );
}

#[test]
fn paused_project_exposed_in_api_skips_webhooks_and_allows_manual_trigger() {
    let s = start("tok");
    let (tx, rx) = std::sync::mpsc::channel();
    s.commands.lock().unwrap().insert("demo".into(), tx);

    // Default: enabled = true on GET /api/projects and GET /api/projects/demo.
    let r = request(s.port, "GET", "/api/projects/demo", Some("tok"), None);
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(json(&r.body)["enabled"], true);

    // Pause project and enable webhook secret + watch_prs.
    {
        let mut guard = s.shared.lock().unwrap();
        guard.config.projects[0].enabled = Some(false);
        guard.config.projects[0].watch_prs = true;
        guard.config.github = Some(lunacy::config::GithubCfg {
            mode: None,
            token: None,
            token_file: None,
            api_url: None,
            webhook_secret: Some("wh-sec".into()),
            webhook_secret_file: None,
            app: None,
        });
    }

    let r = request(s.port, "GET", "/api/projects", Some("tok"), None);
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(json(&r.body)[0]["enabled"], false);
    let r = request(s.port, "GET", "/api/projects/demo", Some("tok"), None);
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(json(&r.body)["enabled"], false);

    // Push webhook -> 202 project is paused.
    let push_body = serde_json::json!({
        "ref": "refs/heads/master",
        "after": "1111111111111111111111111111111111111111",
        "repository": { "full_name": "teppyboy/demo" }
    })
    .to_string();
    let push_sig = api::signature_header("wh-sec", push_body.as_bytes());
    let r = request_with_headers(
        s.port,
        "POST",
        "/api/github/webhook",
        None,
        &[
            ("X-GitHub-Event", "push"),
            ("X-Hub-Signature-256", &push_sig),
        ],
        Some(&push_body),
    );
    assert_eq!(r.status, 202, "{}", r.body);
    let v = json(&r.body);
    assert_eq!(v["queued"], false);
    assert_eq!(v["reason"], "project is paused");

    // Pull request webhook -> 202 project is paused.
    let pr_body = serde_json::json!({
        "action": "opened",
        "repository": { "full_name": "teppyboy/demo" },
        "pull_request": {
            "number": 7,
            "title": "feat: paused pr",
            "head": {
                "sha": "2222222222222222222222222222222222222222",
                "ref": "feat/x",
                "repo": { "full_name": "teppyboy/demo", "fork": false }
            },
            "base": {
                "sha": "1111111111111111111111111111111111111111",
                "ref": "master",
                "repo": { "full_name": "teppyboy/demo", "fork": false }
            }
        }
    })
    .to_string();
    let pr_sig = api::signature_header("wh-sec", pr_body.as_bytes());
    let r = request_with_headers(
        s.port,
        "POST",
        "/api/github/webhook",
        None,
        &[
            ("X-GitHub-Event", "pull_request"),
            ("X-Hub-Signature-256", &pr_sig),
        ],
        Some(&pr_body),
    );
    assert_eq!(r.status, 202, "{}", r.body);
    let v = json(&r.body);
    assert_eq!(v["queued"], false);
    assert_eq!(v["reason"], "project is paused");

    // check_run rerequested webhook -> 202 project is paused.
    let cr_body = serde_json::json!({
        "action": "rerequested",
        "repository": { "full_name": "teppyboy/demo" },
        "check_run": { "head_sha": "3333333333333333333333333333333333333333" }
    })
    .to_string();
    let cr_sig = api::signature_header("wh-sec", cr_body.as_bytes());
    let r = request_with_headers(
        s.port,
        "POST",
        "/api/github/webhook",
        None,
        &[
            ("X-GitHub-Event", "check_run"),
            ("X-Hub-Signature-256", &cr_sig),
        ],
        Some(&cr_body),
    );
    assert_eq!(r.status, 202, "{}", r.body);
    let v = json(&r.body);
    assert_eq!(v["queued"], false);
    assert_eq!(v["reason"], "project is paused");

    assert!(rx.try_recv().is_err(), "no webhook triggers queued");

    // Manual trigger still succeeds on a paused project.
    let r = request(
        s.port,
        "POST",
        "/api/projects/demo/trigger",
        Some("tok"),
        Some(r#"{"force":true}"#),
    );
    assert_eq!(r.status, 202, "{}", r.body);
    assert!(matches!(rx.try_recv(), Ok(Command::Trigger { .. })));
}

#[test]
fn discord_test_endpoint_validation_and_mock_delivery() {
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};

    let s = start("tok");

    // Auth required.
    let r = request(s.port, "POST", "/api/discord/test", None, None);
    assert_eq!(r.status, 401);

    // Unknown project -> 404.
    let r = request(
        s.port,
        "POST",
        "/api/discord/test",
        Some("tok"),
        Some(r#"{"project":"missing"}"#),
    );
    assert_eq!(r.status, 404, "{}", r.body);
    assert_eq!(json(&r.body)["error"], "project not found");

    // Unconfigured global & project -> 400 (even if caller tries passing arbitrary url).
    let r = request(
        s.port,
        "POST",
        "/api/discord/test",
        Some("tok"),
        Some(r#"{"url":"http://127.0.0.1:9/evil"}"#),
    );
    assert_eq!(r.status, 400, "{}", r.body);
    assert_eq!(
        json(&r.body)["error"],
        "discord webhook is disabled or not configured"
    );

    // Spin up a local mock Discord webhook server.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_clone = stop.clone();
    let status_code = Arc::new(AtomicU16::new(204));
    let status_clone = status_code.clone();
    let captured: Arc<Mutex<Vec<(String, serde_json::Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let cap_clone = captured.clone();

    let mock = std::thread::spawn(move || {
        while !stop_clone.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream.set_read_timeout(Some(Duration::from_secs(2))).ok();
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut first_line = String::new();
                    let _ = reader.read_line(&mut first_line);
                    let mut content_length = 0usize;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                            break;
                        }
                        if let Some((k, v)) = line.split_once(':') {
                            if k.trim().eq_ignore_ascii_case("content-length") {
                                content_length = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    let mut body = vec![0u8; content_length];
                    if content_length > 0 {
                        let _ = reader.read_exact(&mut body);
                    }
                    if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&body) {
                        cap_clone
                            .lock()
                            .unwrap()
                            .push((first_line.trim().to_string(), v));
                    }
                    let code = status_clone.load(Ordering::SeqCst);
                    let resp = if code == 204 {
                        "HTTP/1.1 204 No Content\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
                            .to_string()
                    } else {
                        format!(
                            "HTTP/1.1 {code} Error\r\nConnection: close\r\nContent-Length: 4\r\n\r\nfail"
                        )
                    };
                    let _ = stream.write_all(resp.as_bytes());
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    // Configure global webhook.
    {
        let mut guard = s.shared.lock().unwrap();
        guard.config.discord = Some(lunacy::config::DiscordCfg {
            webhook_url: Some(format!("http://{addr}/global")),
            username: Some("GlobalTester".into()),
            ..Default::default()
        });
    }

    // Global test (empty body).
    let r = request(s.port, "POST", "/api/discord/test", Some("tok"), None);
    assert_eq!(r.status, 200, "{}", r.body);
    let v = json(&r.body);
    assert_eq!(v["ok"], true);
    assert_eq!(v["source"], "global");

    // Immediate back-to-back request hits cooldown -> 429.
    let r = request(s.port, "POST", "/api/discord/test", Some("tok"), None);
    assert_eq!(r.status, 429, "{}", r.body);
    assert_eq!(
        json(&r.body)["error"],
        "discord test already in flight; please wait a moment"
    );

    // Project test inheriting global webhook (after cooldown reset).
    s.reset_discord_test_guard();
    let r = request(
        s.port,
        "POST",
        "/api/discord/test",
        Some("tok"),
        Some(r#"{"project":"demo"}"#),
    );
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(json(&r.body)["source"], "global");

    // Project disabled -> 400 even when global is configured.
    {
        let mut guard = s.shared.lock().unwrap();
        guard.config.projects[0].discord_enabled = Some(false);
    }
    let r = request(
        s.port,
        "POST",
        "/api/discord/test",
        Some("tok"),
        Some(r#"{"project":"demo"}"#),
    );
    assert_eq!(r.status, 400, "{}", r.body);
    assert_eq!(
        json(&r.body)["error"],
        "discord webhook is disabled or not configured"
    );

    // Project with custom webhook + username -> source = "project".
    {
        let mut guard = s.shared.lock().unwrap();
        guard.config.projects[0].discord_enabled = Some(true);
        guard.config.projects[0].discord_webhook_url = Some(format!("http://{addr}/project"));
        guard.config.projects[0].discord_username = Some("DemoTester".into());
    }
    s.reset_discord_test_guard();
    let r = request(
        s.port,
        "POST",
        "/api/discord/test",
        Some("tok"),
        Some(r#"{"project":"demo"}"#),
    );
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(json(&r.body)["ok"], true);
    assert_eq!(json(&r.body)["source"], "project");

    // Upstream webhook failure -> 502.
    status_code.store(500, Ordering::SeqCst);
    s.reset_discord_test_guard();
    let r = request(
        s.port,
        "POST",
        "/api/discord/test",
        Some("tok"),
        Some(r#"{"project":"demo"}"#),
    );
    assert_eq!(r.status, 502, "{}", r.body);

    stop.store(true, Ordering::SeqCst);
    mock.join().unwrap();

    let got = captured.lock().unwrap();
    assert_eq!(got.len(), 4, "{got:?}");
    assert!(got[0].0.contains("/global"), "{}", got[0].0);
    assert_eq!(got[0].1["username"], "GlobalTester");
    assert_eq!(got[0].1["embeds"][0]["title"], "[lunacy] test notification");

    assert!(got[2].0.contains("/project"), "{}", got[2].0);
    assert_eq!(got[2].1["username"], "DemoTester");
    assert_eq!(got[2].1["embeds"][0]["title"], "[lunacy] test notification");
}

#[test]
fn discord_test_endpoint_rejects_concurrent_in_flight_request_with_429() {
    use std::net::TcpListener;
    use std::sync::mpsc;

    let s = start("tok");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().unwrap();
    let (accepted_tx, accepted_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();

    let slow_mock = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut content_length = 0usize;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                if k.trim().eq_ignore_ascii_case("content-length") {
                    content_length = v.trim().parse().unwrap_or(0);
                }
            }
        }
        if content_length > 0 {
            let mut body = vec![0u8; content_length];
            let _ = reader.read_exact(&mut body);
        }
        let _ = accepted_tx.send(());
        let _ = release_rx.recv_timeout(Duration::from_secs(5));
        let _ = stream.write_all(
            b"HTTP/1.1 204 No Content\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
        );
    });

    {
        let mut guard = s.shared.lock().unwrap();
        guard.config.discord = Some(lunacy::config::DiscordCfg {
            webhook_url: Some(format!("http://{addr}/slow")),
            ..Default::default()
        });
    }

    let port = s.port;
    let first =
        std::thread::spawn(move || request(port, "POST", "/api/discord/test", Some("tok"), None));

    // Wait until the first request is in-flight against the slow mock server.
    accepted_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("first request reached mock");

    // Second concurrent request gets 429 immediately.
    let second = request(s.port, "POST", "/api/discord/test", Some("tok"), None);
    assert_eq!(second.status, 429, "{}", second.body);
    assert_eq!(
        json(&second.body)["error"],
        "discord test already in flight; please wait a moment"
    );

    let _ = release_tx.send(());
    let first_reply = first.join().unwrap();
    assert_eq!(first_reply.status, 200, "{}", first_reply.body);
    slow_mock.join().unwrap();
}

#[test]
fn retry_run_endpoint_requeues_regular_and_pr_runs_and_enforces_guards() {
    let s = start("tok");
    let (tx, rx) = std::sync::mpsc::channel();
    s.commands.lock().unwrap().insert("demo".into(), tx);

    // 1. Auth required.
    let r = request(s.port, "POST", "/api/runs/demo-1-aaa/retry", None, None);
    assert_eq!(r.status, 401);

    // 2. Unknown run -> 404.
    let r = request(
        s.port,
        "POST",
        "/api/runs/demo-999-missing/retry",
        Some("tok"),
        None,
    );
    assert_eq!(r.status, 404, "{}", r.body);
    assert_eq!(json(&r.body)["error"], "run not found");

    // 3. Regular failed run -> 202 and Command::Trigger preserves sha + git_ref with force=true.
    let mut regular = lunacy::model::Run::new(
        "demo",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "fix: flaky test".into(),
        lunacy::model::Trigger::Webhook,
        Vec::new(),
    );
    regular.id = "demo-1001-aaaaaaa".into();
    regular.status = lunacy::model::RunStatus::Failure;
    regular.git_ref = Some("master".into());
    regular.finished_at = Some(regular.started_at + 5);
    lunacy::model::persist_run(&s.state_dir, &regular).unwrap();

    let r = request(
        s.port,
        "POST",
        "/api/runs/demo-1001-aaaaaaa/retry",
        Some("tok"),
        None,
    );
    assert_eq!(r.status, 202, "{}", r.body);
    let v = json(&r.body);
    assert_eq!(v["queued"], true);
    assert_eq!(v["project"], "demo");
    assert_eq!(v["sha"], "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    assert_eq!(v["run_id"], "demo-1001-aaaaaaa");
    match rx.recv_timeout(Duration::from_secs(5)).expect("cmd") {
        Command::Trigger {
            sha,
            force,
            trigger,
            git_ref,
            pr,
            deploy_only,
            force_deploy,
            trigger_reason,
            reserved,
        } => {
            if let Some((slot, _)) = reserved {
                s.shared.lock().unwrap().projects[0].release_pending_slot(slot);
            }
            assert_eq!(
                sha.as_deref(),
                Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
            );
            assert!(force);
            assert_eq!(trigger, lunacy::model::Trigger::Manual);
            assert_eq!(git_ref.as_deref(), Some("master"));
            assert!(pr.is_none());
            assert!(!deploy_only);
            assert!(!force_deploy);
            assert_eq!(
                trigger_reason.as_deref(),
                Some("Retry of demo-1001-aaaaaaa")
            );
        }
        other => panic!("unexpected command: {other:?}"),
    }

    // 4. PR run retry preserves full PrContext and git_ref (CI-only on worker).
    let mut pr_run = lunacy::model::Run::new(
        "demo",
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        "feat: pr work".into(),
        lunacy::model::Trigger::PullRequest,
        Vec::new(),
    );
    pr_run.id = "demo-1002-bbbbbbb".into();
    pr_run.status = lunacy::model::RunStatus::Failure;
    pr_run.git_ref = Some("feat/pr-77".into());
    pr_run.pr_number = Some(77);
    pr_run.pr_title = Some("feat: pr work".into());
    pr_run.pr_head_ref = Some("feat/pr-77".into());
    pr_run.pr_base_ref = Some("master".into());
    pr_run.finished_at = Some(pr_run.started_at + 5);
    lunacy::model::persist_run(&s.state_dir, &pr_run).unwrap();

    let r = request(
        s.port,
        "POST",
        "/api/runs/demo-1002-bbbbbbb/retry",
        Some("tok"),
        None,
    );
    assert_eq!(r.status, 202, "{}", r.body);
    let v = json(&r.body);
    assert_eq!(v["queued"], true);
    assert_eq!(v["project"], "demo");
    assert_eq!(v["sha"], "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
    assert_eq!(v["run_id"], "demo-1002-bbbbbbb");
    match rx.recv_timeout(Duration::from_secs(5)).expect("pr cmd") {
        Command::Trigger {
            sha,
            force,
            trigger,
            git_ref,
            pr,
            deploy_only,
            force_deploy,
            trigger_reason,
            reserved,
        } => {
            if let Some((slot, _)) = reserved {
                s.shared.lock().unwrap().projects[0].release_pending_slot(slot);
            }
            assert_eq!(
                sha.as_deref(),
                Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
            );
            assert!(force);
            assert_eq!(trigger, lunacy::model::Trigger::Manual);
            assert_eq!(git_ref.as_deref(), Some("feat/pr-77"));
            let pr = pr.expect("PrContext preserved");
            assert_eq!(pr.number, 77);
            assert_eq!(pr.title, "feat: pr work");
            assert_eq!(pr.head_ref, "feat/pr-77");
            assert_eq!(pr.base_ref, "master");
            assert!(pr.base_sha.is_empty());
            assert!(!deploy_only);
            assert!(!force_deploy);
            assert_eq!(
                trigger_reason.as_deref(),
                Some("Retry of demo-1002-bbbbbbb")
            );
        }
        other => panic!("unexpected command: {other:?}"),
    }

    // 5. Running project -> 409.
    s.shared.lock().unwrap().projects[0].running = true;
    let r = request(
        s.port,
        "POST",
        "/api/runs/demo-1001-aaaaaaa/retry",
        Some("tok"),
        None,
    );
    assert_eq!(r.status, 409, "{}", r.body);
    assert_eq!(json(&r.body)["error"], "project is already running");
    s.shared.lock().unwrap().projects[0].running = false;

    // 6. Project removed from config -> 404.
    let mut removed_run = lunacy::model::Run::new(
        "deleted-proj",
        "cccccccccccccccccccccccccccccccccccccccc",
        "old".into(),
        lunacy::model::Trigger::Manual,
        Vec::new(),
    );
    removed_run.id = "deleted-proj-1003-ccccccc".into();
    removed_run.status = lunacy::model::RunStatus::Failure;
    lunacy::model::persist_run(&s.state_dir, &removed_run).unwrap();
    let r = request(
        s.port,
        "POST",
        "/api/runs/deleted-proj-1003-ccccccc/retry",
        Some("tok"),
        None,
    );
    assert_eq!(r.status, 404, "{}", r.body);
    assert_eq!(json(&r.body)["error"], "project not found");
}

#[test]
fn check_run_requested_action_webhook_handles_retry_ci_retry_deploy_and_pr_safety() {
    let s = start("tok");
    let secret = "wh-action-secret";
    let (tx, rx) = std::sync::mpsc::channel();
    s.commands.lock().unwrap().insert("demo".into(), tx);
    {
        let mut guard = s.shared.lock().unwrap();
        guard.config.github = Some(lunacy::config::GithubCfg {
            mode: None,
            token: None,
            token_file: None,
            api_url: None,
            webhook_secret: Some(secret.into()),
            webhook_secret_file: None,
            app: None,
        });
    }

    // Persist a branch run and a PR run so external_id lookup can restore context.
    let mut branch_run = lunacy::model::Run::new(
        "demo",
        "1111111111111111111111111111111111111111",
        "release: main".into(),
        lunacy::model::Trigger::Webhook,
        Vec::new(),
    );
    branch_run.id = "demo-2001-1111111".into();
    branch_run.status = lunacy::model::RunStatus::Failure;
    branch_run.git_ref = Some("tags/v2.0.0".into());
    lunacy::model::persist_run(&s.state_dir, &branch_run).unwrap();

    let mut pr_run = lunacy::model::Run::new(
        "demo",
        "2222222222222222222222222222222222222222",
        "feat: pr retry".into(),
        lunacy::model::Trigger::PullRequest,
        Vec::new(),
    );
    pr_run.id = "demo-2002-2222222".into();
    pr_run.status = lunacy::model::RunStatus::Failure;
    pr_run.git_ref = Some("feat/pr-99".into());
    pr_run.pr_number = Some(99);
    pr_run.pr_title = Some("feat: pr retry".into());
    pr_run.pr_head_ref = Some("feat/pr-99".into());
    pr_run.pr_base_ref = Some("master".into());
    lunacy::model::persist_run(&s.state_dir, &pr_run).unwrap();

    let send_check_run = |payload: &serde_json::Value| {
        let body = payload.to_string();
        let sig = api::signature_header(secret, body.as_bytes());
        request_with_headers(
            s.port,
            "POST",
            "/api/github/webhook",
            None,
            &[
                ("X-GitHub-Event", "check_run"),
                ("X-Hub-Signature-256", &sig),
            ],
            Some(&body),
        )
    };

    // 1. retry_ci on PR run preserves PR context and queues full CI (deploy_only=false).
    let r = send_check_run(&serde_json::json!({
        "action": "requested_action",
        "requested_action": { "identifier": "retry_ci" },
        "repository": { "full_name": "teppyboy/demo" },
        "check_run": {
            "head_sha": "2222222222222222222222222222222222222222",
            "external_id": "demo-2002-2222222"
        }
    }));
    assert_eq!(r.status, 202, "{}", r.body);
    assert_eq!(json(&r.body)["queued"], true);
    match rx
        .recv_timeout(Duration::from_secs(5))
        .expect("retry_ci cmd")
    {
        Command::Trigger {
            sha,
            force,
            trigger,
            git_ref,
            pr,
            deploy_only,
            force_deploy,
            trigger_reason,
            reserved: _,
        } => {
            assert_eq!(
                sha.as_deref(),
                Some("2222222222222222222222222222222222222222")
            );
            assert!(force);
            assert_eq!(trigger, lunacy::model::Trigger::Webhook);
            assert_eq!(git_ref.as_deref(), Some("feat/pr-99"));
            let pr = pr.expect("PR context preserved from external_id");
            assert_eq!(pr.number, 99);
            assert_eq!(pr.head_ref, "feat/pr-99");
            assert_eq!(pr.base_ref, "master");
            assert!(!deploy_only);
            assert!(!force_deploy);
            assert_eq!(trigger_reason.as_deref(), Some("GitHub action: Retry CI"));
        }
        other => panic!("unexpected command: {other:?}"),
    }

    // 2. retry_deploy on branch/tag run queues deploy_only=true, force_deploy=true, preserving git_ref.
    let r = send_check_run(&serde_json::json!({
        "action": "requested_action",
        "requested_action": { "identifier": "retry_deploy" },
        "repository": { "full_name": "teppyboy/demo" },
        "check_run": {
            "head_sha": "1111111111111111111111111111111111111111",
            "external_id": "demo-2001-1111111"
        }
    }));
    assert_eq!(r.status, 202, "{}", r.body);
    assert_eq!(json(&r.body)["queued"], true);
    match rx
        .recv_timeout(Duration::from_secs(5))
        .expect("retry_deploy cmd")
    {
        Command::Trigger {
            sha,
            force,
            trigger,
            git_ref,
            pr,
            deploy_only,
            force_deploy,
            trigger_reason,
            reserved: _,
        } => {
            assert_eq!(
                sha.as_deref(),
                Some("1111111111111111111111111111111111111111")
            );
            assert!(force);
            assert_eq!(trigger, lunacy::model::Trigger::Webhook);
            assert_eq!(git_ref.as_deref(), Some("tags/v2.0.0"));
            assert!(pr.is_none());
            assert!(deploy_only);
            assert!(force_deploy);
            assert_eq!(
                trigger_reason.as_deref(),
                Some("GitHub action: Retry Deploy")
            );
        }
        other => panic!("unexpected command: {other:?}"),
    }

    // 3. retry_deploy on PR run MUST be refused (pull requests cannot deploy).
    let r = send_check_run(&serde_json::json!({
        "action": "requested_action",
        "requested_action": { "identifier": "retry_deploy" },
        "repository": { "full_name": "teppyboy/demo" },
        "check_run": {
            "head_sha": "2222222222222222222222222222222222222222",
            "external_id": "demo-2002-2222222"
        }
    }));
    assert_eq!(r.status, 202, "{}", r.body);
    let v = json(&r.body);
    assert_eq!(v["queued"], false);
    assert_eq!(v["reason"], "pull requests cannot deploy");
    assert!(rx.try_recv().is_err(), "PR retry_deploy must queue nothing");

    // 4. Unknown requested_action identifier is ignored cleanly.
    let r = send_check_run(&serde_json::json!({
        "action": "requested_action",
        "requested_action": { "identifier": "something_else" },
        "repository": { "full_name": "teppyboy/demo" },
        "check_run": {
            "head_sha": "1111111111111111111111111111111111111111"
        }
    }));
    assert_eq!(r.status, 202, "{}", r.body);
    assert_eq!(json(&r.body)["queued"], false);
    assert_eq!(json(&r.body)["reason"], "ignored requested_action");
    assert!(rx.try_recv().is_err());

    // 5. Paused project skips requested_action too.
    s.shared.lock().unwrap().config.projects[0].enabled = Some(false);
    let r = send_check_run(&serde_json::json!({
        "action": "requested_action",
        "requested_action": { "identifier": "retry_ci" },
        "repository": { "full_name": "teppyboy/demo" },
        "check_run": {
            "head_sha": "1111111111111111111111111111111111111111",
            "external_id": "demo-2001-1111111"
        }
    }));
    assert_eq!(r.status, 202, "{}", r.body);
    assert_eq!(json(&r.body)["queued"], false);
    assert_eq!(json(&r.body)["reason"], "project is paused");
    assert!(rx.try_recv().is_err());
}

#[test]
fn api_trigger_deploy_and_retry_populate_default_and_custom_trigger_reasons() {
    let s = start("tok");
    let (tx, rx) = std::sync::mpsc::channel();
    s.commands.lock().unwrap().insert("demo".into(), tx);
    let sha = "1111111111111111111111111111111111111111";
    {
        let mut guard = s.shared.lock().unwrap();
        guard.config.projects[0].deploy = vec![shell_step("Publish", "true")];
        guard.projects[0].upstream_sha = Some(sha.into());
    }

    let recv_reason = || match rx.recv_timeout(Duration::from_secs(5)).expect("cmd") {
        Command::Trigger {
            trigger_reason,
            reserved,
            ..
        } => {
            if let Some((slot, _)) = reserved {
                s.shared.lock().unwrap().projects[0].release_pending_slot(slot);
            }
            trigger_reason
        }
        other => panic!("unexpected command: {other:?}"),
    };

    // 1. POST /api/projects/{name}/trigger defaults + explicit reason.
    let r = request(
        s.port,
        "POST",
        "/api/projects/demo/trigger",
        Some("tok"),
        None,
    );
    assert_eq!(r.status, 202, "{}", r.body);
    assert_eq!(recv_reason().as_deref(), Some("Manual API trigger"));

    let r = request(
        s.port,
        "POST",
        "/api/projects/demo/trigger",
        Some("tok"),
        Some(r#"{"force": true}"#),
    );
    assert_eq!(r.status, 202, "{}", r.body);
    assert_eq!(recv_reason().as_deref(), Some("Manual API trigger (force)"));

    let r = request(
        s.port,
        "POST",
        "/api/projects/demo/trigger",
        Some("tok"),
        Some(r#"{"pr_number": 42}"#),
    );
    assert_eq!(r.status, 202, "{}", r.body);
    assert_eq!(recv_reason().as_deref(), Some("Manual PR #42 trigger"));

    let r = request(
        s.port,
        "POST",
        "/api/projects/demo/trigger",
        Some("tok"),
        Some(r#"{"deploy_only": true}"#),
    );
    assert_eq!(r.status, 202, "{}", r.body);
    assert_eq!(recv_reason().as_deref(), Some("Manual force deploy"));

    let r = request(
        s.port,
        "POST",
        "/api/projects/demo/trigger",
        Some("tok"),
        Some(r#"{"force": true, "reason": "  Hotfix\n  deploy\tcheck  "}"#),
    );
    assert_eq!(r.status, 202, "{}", r.body);
    assert_eq!(recv_reason().as_deref(), Some("Hotfix deploy check"));

    // 2. POST /api/projects/{name}/deploy: empty body, {}, and explicit reason.
    let r = request(
        s.port,
        "POST",
        "/api/projects/demo/deploy",
        Some("tok"),
        None,
    );
    assert_eq!(r.status, 202, "{}", r.body);
    assert_eq!(recv_reason().as_deref(), Some("Force deploy"));

    let r = request(
        s.port,
        "POST",
        "/api/projects/demo/deploy",
        Some("tok"),
        Some("{}"),
    );
    assert_eq!(r.status, 202, "{}", r.body);
    assert_eq!(recv_reason().as_deref(), Some("Force deploy"));

    let r = request(
        s.port,
        "POST",
        "/api/projects/demo/deploy",
        Some("tok"),
        Some(r#"{"reason": "Promote verified build"}"#),
    );
    assert_eq!(r.status, 202, "{}", r.body);
    assert_eq!(recv_reason().as_deref(), Some("Promote verified build"));

    // 3. Persist two runs (one with trigger_reason, one without) and verify GET /api/runs/{id}.
    let mut run_with_reason = lunacy::model::Run::new(
        "demo",
        sha,
        "feat: release".into(),
        lunacy::model::Trigger::Webhook,
        Vec::new(),
    );
    run_with_reason.id = "demo-5001-1111111".into();
    run_with_reason.status = lunacy::model::RunStatus::Failure;
    run_with_reason.git_ref = Some("master".into());
    run_with_reason.trigger_reason = Some("GitHub push webhook (master by alice)".into());
    lunacy::model::persist_run(&s.state_dir, &run_with_reason).unwrap();

    let mut run_without_reason = lunacy::model::Run::new(
        "demo",
        sha,
        "chore: legacy".into(),
        lunacy::model::Trigger::Poll,
        Vec::new(),
    );
    run_without_reason.id = "demo-5000-1111111".into();
    run_without_reason.status = lunacy::model::RunStatus::Success;
    lunacy::model::persist_run(&s.state_dir, &run_without_reason).unwrap();

    let r = request(
        s.port,
        "GET",
        "/api/runs/demo-5001-1111111",
        Some("tok"),
        None,
    );
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        json(&r.body)["trigger_reason"],
        "GitHub push webhook (master by alice)"
    );

    let r = request(
        s.port,
        "GET",
        "/api/runs/demo-5000-1111111",
        Some("tok"),
        None,
    );
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(json(&r.body).get("trigger_reason").is_none());

    // 4. POST /api/runs/{id}/deploy: empty body default + explicit reason.
    let r = request(
        s.port,
        "POST",
        "/api/runs/demo-5001-1111111/deploy",
        Some("tok"),
        None,
    );
    assert_eq!(r.status, 202, "{}", r.body);
    assert_eq!(
        recv_reason().as_deref(),
        Some("Force deploy of demo-5001-1111111")
    );

    let r = request(
        s.port,
        "POST",
        "/api/runs/demo-5001-1111111/deploy",
        Some("tok"),
        Some(r#"{"reason": "Rollback to known good"}"#),
    );
    assert_eq!(r.status, 202, "{}", r.body);
    assert_eq!(recv_reason().as_deref(), Some("Rollback to known good"));

    // 5. POST /api/runs/{id}/retry: empty body, {}, explicit reason, and invalid JSON -> 400.
    let r = request(
        s.port,
        "POST",
        "/api/runs/demo-5001-1111111/retry",
        Some("tok"),
        None,
    );
    assert_eq!(r.status, 202, "{}", r.body);
    assert_eq!(recv_reason().as_deref(), Some("Retry of demo-5001-1111111"));

    let r = request(
        s.port,
        "POST",
        "/api/runs/demo-5001-1111111/retry",
        Some("tok"),
        Some("{}"),
    );
    assert_eq!(r.status, 202, "{}", r.body);
    assert_eq!(recv_reason().as_deref(), Some("Retry of demo-5001-1111111"));

    let r = request(
        s.port,
        "POST",
        "/api/runs/demo-5001-1111111/retry",
        Some("tok"),
        Some(r#"{"reason": "Transient network flake"}"#),
    );
    assert_eq!(r.status, 202, "{}", r.body);
    assert_eq!(recv_reason().as_deref(), Some("Transient network flake"));

    let r = request(
        s.port,
        "POST",
        "/api/runs/demo-5001-1111111/retry",
        Some("tok"),
        Some("{not-valid-json"),
    );
    assert_eq!(r.status, 400, "{}", r.body);
    assert!(rx.try_recv().is_err());
}

#[test]
fn webhooks_include_actor_in_trigger_reason_for_push_tag_pr_and_check_events() {
    let s = start("tok");
    let secret = "wh-reason-secret";
    let (tx, rx) = std::sync::mpsc::channel();
    s.commands.lock().unwrap().insert("demo".into(), tx);
    {
        let mut guard = s.shared.lock().unwrap();
        guard.config.github = Some(lunacy::config::GithubCfg {
            mode: None,
            token: None,
            token_file: None,
            api_url: None,
            webhook_secret: Some(secret.into()),
            webhook_secret_file: None,
            app: None,
        });
        guard.config.projects[0].watch_prs = true;
        guard.config.projects[0].watch_tags = true;
    }

    let send = |event: &str, payload: serde_json::Value| {
        let body = payload.to_string();
        let sig = api::signature_header(secret, body.as_bytes());
        let r = request_with_headers(
            s.port,
            "POST",
            "/api/github/webhook",
            None,
            &[("X-GitHub-Event", event), ("X-Hub-Signature-256", &sig)],
            Some(&body),
        );
        assert_eq!(r.status, 202, "{event}: {}", r.body);
        assert_eq!(json(&r.body)["queued"], true, "{event}: {}", r.body);
        match rx.recv_timeout(Duration::from_secs(5)).expect("cmd") {
            Command::Trigger { trigger_reason, .. } => trigger_reason,
            other => panic!("unexpected command: {other:?}"),
        }
    };

    // push (branch) with sender.login
    let reason = send(
        "push",
        serde_json::json!({
            "ref": "refs/heads/master",
            "after": "1111111111111111111111111111111111111111",
            "repository": { "full_name": "teppyboy/demo" },
            "sender": { "login": "alice" },
            "pusher": { "name": "alice-git" }
        }),
    );
    assert_eq!(
        reason.as_deref(),
        Some("GitHub push webhook (master by alice)")
    );

    // push (branch) falling back to pusher.name
    let reason = send(
        "push",
        serde_json::json!({
            "ref": "refs/heads/master",
            "after": "2222222222222222222222222222222222222222",
            "repository": { "full_name": "teppyboy/demo" },
            "pusher": { "name": "bob" }
        }),
    );
    assert_eq!(
        reason.as_deref(),
        Some("GitHub push webhook (master by bob)")
    );

    // push (branch) without actor
    let reason = send(
        "push",
        serde_json::json!({
            "ref": "refs/heads/master",
            "after": "3333333333333333333333333333333333333333",
            "repository": { "full_name": "teppyboy/demo" }
        }),
    );
    assert_eq!(reason.as_deref(), Some("GitHub push webhook (master)"));

    // push (tag) with sender.login and without actor
    let reason = send(
        "push",
        serde_json::json!({
            "ref": "refs/tags/v2.3.4",
            "after": "4444444444444444444444444444444444444444",
            "repository": { "full_name": "teppyboy/demo" },
            "sender": { "login": "release-bot" }
        }),
    );
    assert_eq!(
        reason.as_deref(),
        Some("GitHub tag webhook (v2.3.4 by release-bot)")
    );

    let reason = send(
        "push",
        serde_json::json!({
            "ref": "refs/tags/v2.3.5",
            "after": "5555555555555555555555555555555555555555",
            "repository": { "full_name": "teppyboy/demo" }
        }),
    );
    assert_eq!(reason.as_deref(), Some("GitHub tag webhook (v2.3.5)"));

    // pull_request with sender.login and without actor
    let reason = send(
        "pull_request",
        serde_json::json!({
            "action": "synchronize",
            "repository": { "full_name": "teppyboy/demo" },
            "sender": { "login": "octocat" },
            "pull_request": {
                "number": 88,
                "title": "feat: sync",
                "head": {
                    "sha": "6666666666666666666666666666666666666666",
                    "ref": "feat/sync",
                    "repo": { "full_name": "teppyboy/demo", "fork": false }
                },
                "base": {
                    "sha": "1111111111111111111111111111111111111111",
                    "ref": "master",
                    "repo": { "full_name": "teppyboy/demo", "fork": false }
                }
            }
        }),
    );
    assert_eq!(
        reason.as_deref(),
        Some("GitHub PR #88 synchronize by octocat")
    );

    let reason = send(
        "pull_request",
        serde_json::json!({
            "action": "opened",
            "repository": { "full_name": "teppyboy/demo" },
            "pull_request": {
                "number": 89,
                "title": "feat: open",
                "head": {
                    "sha": "7777777777777777777777777777777777777777",
                    "ref": "feat/open",
                    "repo": { "full_name": "teppyboy/demo", "fork": false }
                },
                "base": {
                    "sha": "1111111111111111111111111111111111111111",
                    "ref": "master",
                    "repo": { "full_name": "teppyboy/demo", "fork": false }
                }
            }
        }),
    );
    assert_eq!(reason.as_deref(), Some("GitHub PR #89 opened"));

    // check_run rerequested + requested_action (retry_ci / retry_deploy) with sender.login
    let reason = send(
        "check_run",
        serde_json::json!({
            "action": "rerequested",
            "repository": { "full_name": "teppyboy/demo" },
            "sender": { "login": "alice" },
            "check_run": { "head_sha": "1111111111111111111111111111111111111111" }
        }),
    );
    assert_eq!(reason.as_deref(), Some("GitHub check re-run by alice"));

    let reason = send(
        "check_suite",
        serde_json::json!({
            "action": "rerequested",
            "repository": { "full_name": "teppyboy/demo" },
            "check_suite": { "head_sha": "1111111111111111111111111111111111111111" }
        }),
    );
    assert_eq!(reason.as_deref(), Some("GitHub check re-run"));

    let reason = send(
        "check_run",
        serde_json::json!({
            "action": "requested_action",
            "requested_action": { "identifier": "retry_ci" },
            "repository": { "full_name": "teppyboy/demo" },
            "sender": { "login": "bob" },
            "check_run": { "head_sha": "1111111111111111111111111111111111111111" }
        }),
    );
    assert_eq!(reason.as_deref(), Some("GitHub action: Retry CI by bob"));

    let reason = send(
        "check_run",
        serde_json::json!({
            "action": "requested_action",
            "requested_action": { "identifier": "retry_deploy" },
            "repository": { "full_name": "teppyboy/demo" },
            "sender": { "login": "carol" },
            "check_run": { "head_sha": "1111111111111111111111111111111111111111" }
        }),
    );
    assert_eq!(
        reason.as_deref(),
        Some("GitHub action: Retry Deploy by carol")
    );
}

#[test]
fn concurrent_project_endpoints_expose_active_runs_and_enforce_capacity() {
    use lunacy::daemon::ActiveRun;
    use std::sync::atomic::{AtomicBool, Ordering};

    let s = start("");
    let (tx, rx) = std::sync::mpsc::channel::<Command>();
    s.commands.lock().unwrap().insert("demo".into(), tx);

    let sha = "1111111111111111111111111111111111111111";
    let mut finished_run = lunacy::model::Run::new(
        "demo",
        sha,
        "done".into(),
        lunacy::model::Trigger::Manual,
        vec![],
    );
    finished_run.status = lunacy::model::RunStatus::Success;
    finished_run.finished_at = Some(finished_run.started_at + 5);
    lunacy::model::persist_run(&s.state_dir, &finished_run).unwrap();

    let active1 = lunacy::model::Run::new(
        "demo",
        sha,
        "active 1".into(),
        lunacy::model::Trigger::Manual,
        vec![],
    );
    let active2 = lunacy::model::Run::new(
        "demo",
        sha,
        "active 2".into(),
        lunacy::model::Trigger::Manual,
        vec![],
    );
    let cancel1 = Arc::new(AtomicBool::new(false));
    let cancel2 = Arc::new(AtomicBool::new(false));

    // Configure project with deploy step + max_concurrent_runs = 2 + 1 active run.
    {
        let mut guard = s.shared.lock().unwrap();
        guard.config.projects[0].checkout = Checkout::Worktree;
        guard.config.projects[0].max_concurrent_runs = Some(2);
        guard.config.projects[0].deploy = vec![shell_step("Deploy", "true")];
        guard.projects[0].upstream_sha = Some(sha.into());
        guard.projects[0].running = true;
        guard.projects[0].current_run = Some(active1.clone());
        guard.projects[0].cancel = Some(cancel1.clone());
        guard.projects[0].active_runs.push(ActiveRun {
            run: active1.clone(),
            cancel: cancel1.clone(),
            slot: 0,
        });
    }

    // GET /api/projects/demo exposes active_runs and max_concurrent_runs while preserving running & current_run.
    let r = request(s.port, "GET", "/api/projects/demo", None, None);
    assert_eq!(r.status, 200, "{}", r.body);
    let v = json(&r.body);
    assert_eq!(v["running"], true);
    assert_eq!(v["current_run"]["id"], active1.id);
    assert_eq!(v["max_concurrent_runs"], 2);
    assert_eq!(v["active_runs"].as_array().unwrap().len(), 1);
    assert_eq!(v["active_runs"][0]["id"], active1.id);

    // Below capacity (1 < 2): trigger, project deploy, run retry, and run deploy all succeed with 202!
    let consume_reserved = || match rx.try_recv().expect("cmd") {
        Command::Trigger { reserved, .. } => {
            let (slot, _) = reserved.expect("API trigger must reserve a pending slot");
            s.shared.lock().unwrap().projects[0].release_pending_slot(slot);
        }
        other => panic!("unexpected command: {other:?}"),
    };

    let r = request(
        s.port,
        "POST",
        "/api/projects/demo/trigger",
        None,
        Some(r#"{"force":true}"#),
    );
    assert_eq!(r.status, 202, "{}", r.body);
    consume_reserved();

    let r = request(
        s.port,
        "POST",
        "/api/projects/demo/deploy",
        None,
        Some("{}"),
    );
    assert_eq!(r.status, 202, "{}", r.body);
    consume_reserved();

    let r = request(
        s.port,
        "POST",
        &format!("/api/runs/{}/retry", finished_run.id),
        None,
        Some("{}"),
    );
    assert_eq!(r.status, 202, "{}", r.body);
    consume_reserved();

    let r = request(
        s.port,
        "POST",
        &format!("/api/runs/{}/deploy", finished_run.id),
        None,
        Some("{}"),
    );
    assert_eq!(r.status, 202, "{}", r.body);
    consume_reserved();

    // Now fill capacity to 2/2 active runs.
    {
        let mut guard = s.shared.lock().unwrap();
        guard.projects[0].current_run = Some(active2.clone());
        guard.projects[0].cancel = Some(cancel2.clone());
        guard.projects[0].active_runs.push(ActiveRun {
            run: active2.clone(),
            cancel: cancel2.clone(),
            slot: 1,
        });
    }

    let r = request(s.port, "GET", "/api/projects/demo", None, None);
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(json(&r.body)["active_runs"].as_array().unwrap().len(), 2);

    // At capacity (2 >= 2): all four endpoints return 409 "project is already running".
    for (path, body) in [
        (
            "/api/projects/demo/trigger".to_string(),
            r#"{"force":true}"#,
        ),
        ("/api/projects/demo/deploy".to_string(), "{}"),
        (format!("/api/runs/{}/retry", finished_run.id), "{}"),
        (format!("/api/runs/{}/deploy", finished_run.id), "{}"),
    ] {
        let r = request(s.port, "POST", &path, None, Some(body));
        assert_eq!(r.status, 409, "{path}: {}", r.body);
        assert_eq!(json(&r.body)["error"], "project is already running");
    }

    // Cancelling active1 by run id cancels ONLY active1, leaving active2 untouched.
    let r = request(
        s.port,
        "POST",
        &format!("/api/runs/{}/cancel", active1.id),
        None,
        None,
    );
    assert_eq!(r.status, 202, "{}", r.body);
    assert!(cancel1.load(Ordering::SeqCst));
    assert!(
        !cancel2.load(Ordering::SeqCst),
        "sibling run must not be cancelled"
    );

    // PUT /api/config hot-reloads general.max_concurrent_runs onto the live ConcurrencyGate.
    let mut cfg = s.shared.lock().unwrap().config.clone();
    cfg.general.max_concurrent_runs = 4;
    let body = serde_json::to_string(&cfg).unwrap();
    let r = request(s.port, "PUT", "/api/config", None, Some(&body));
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(s.shared.lock().unwrap().concurrency_gate.limit(), 4);
}

#[test]
fn api_trigger_atomically_enforces_capacity_cancels_pending_and_releases_on_send_failure() {
    use std::sync::atomic::Ordering;

    let s = start("tok");
    let (tx, rx) = std::sync::mpsc::channel::<Command>();
    s.commands.lock().unwrap().insert("demo".into(), tx);
    {
        let mut guard = s.shared.lock().unwrap();
        guard.config.projects[0].checkout = Checkout::Worktree;
        guard.config.projects[0].max_concurrent_runs = Some(2);
    }

    // Fire 4 concurrent triggers before any worker wakes up to read `rx`:
    // atomic PendingSlot reservation MUST allow exactly 2 (202) and reject 2 (409).
    let barrier = Arc::new(std::sync::Barrier::new(4));
    let mut handles = Vec::new();
    for _ in 0..4 {
        let b = barrier.clone();
        let port = s.port;
        handles.push(std::thread::spawn(move || {
            b.wait();
            request(
                port,
                "POST",
                "/api/projects/demo/trigger",
                Some("tok"),
                Some(r#"{"force":true}"#),
            )
        }));
    }
    let responses: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let summary: Vec<(u16, String)> = responses
        .iter()
        .map(|r| (r.status, r.body.clone()))
        .collect();
    let ok_count = responses.iter().filter(|r| r.status == 202).count();
    let conflict_count = responses.iter().filter(|r| r.status == 409).count();
    assert_eq!(
        ok_count, 2,
        "expected exactly 2 accepted triggers: {summary:?}"
    );
    assert_eq!(
        conflict_count, 2,
        "expected exactly 2 409 conflicts: {summary:?}"
    );
    assert_eq!(s.shared.lock().unwrap().projects[0].active_run_count(), 2);

    // Collect the 2 reserved slots + cancel flags from rx (distinct slots 0 and 1).
    let mut reserved_tokens = Vec::new();
    for _ in 0..2 {
        match rx.try_recv().expect("trigger cmd") {
            Command::Trigger { reserved, .. } => {
                reserved_tokens.push(reserved.expect("reserved slot"));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }
    assert!(rx.try_recv().is_err(), "only 2 triggers should be queued");
    let mut slots: Vec<usize> = reserved_tokens.iter().map(|(s, _)| *s).collect();
    slots.sort();
    assert_eq!(slots, vec![0, 1]);

    // POST /api/projects/demo/cancel sets cancel on all reserved slots and emits Command::CancelQueued.
    let r = request(
        s.port,
        "POST",
        "/api/projects/demo/cancel",
        Some("tok"),
        None,
    );
    assert_eq!(r.status, 202, "{}", r.body);
    for (_, cancel) in &reserved_tokens {
        assert!(
            cancel.load(Ordering::SeqCst),
            "reserved pending slot must be marked cancelled"
        );
    }
    assert!(
        matches!(rx.try_recv(), Ok(Command::CancelQueued)),
        "cancel_project must emit Command::CancelQueued"
    );

    // Release the 2 slots and drop rx (disconnected worker channel):
    // trigger must return 503 AND release the reserved pending slot cleanly.
    {
        let mut guard = s.shared.lock().unwrap();
        guard.projects[0].release_pending_slot(0);
        guard.projects[0].release_pending_slot(1);
    }
    drop(rx);

    let r = request(
        s.port,
        "POST",
        "/api/projects/demo/trigger",
        Some("tok"),
        Some(r#"{"force":true}"#),
    );
    assert_eq!(r.status, 503, "{}", r.body);
    assert_eq!(
        s.shared.lock().unwrap().projects[0].active_run_count(),
        0,
        "failed tx.send must release reserved pending slot"
    );
}

/// The daemon builds its JSON by hand (`api.rs`) and every client parses it with
/// `lunacy-client`'s types. Decode each endpoint's real answer with those exact types, with
/// unknown fields reported, so a field renamed or retyped on either side fails here instead
/// of showing up as a blank value in the UI or the CLI.
#[test]
fn client_types_decode_every_daemon_response() {
    use lunacy_client::model as wire;
    use serde::de::DeserializeOwned;

    fn decode<T: DeserializeOwned>(what: &str, body: &str) -> T {
        let de = &mut serde_json::Deserializer::from_str(body);
        let mut unknown = Vec::new();
        let value: T = serde_ignored::deserialize(de, |path| unknown.push(path.to_string()))
            .unwrap_or_else(|e| {
                panic!("{what}: client type rejects the daemon's JSON ({e}): {body}")
            });
        assert!(
            unknown.is_empty(),
            "{what}: daemon sends fields the client type drops: {unknown:?}"
        );
        value
    }

    let s = start("");
    let mut run = lunacy::model::Run::new(
        "demo",
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        "feat: contract".into(),
        lunacy::model::Trigger::Manual,
        vec![lunacy::model::Step {
            phase: lunacy::model::Phase::Ci,
            name: "act".into(),
            status: lunacy::model::StepStatus::Success,
            duration_ms: Some(10),
            exit_code: Some(0),
            kind: StepKind::Act,
            substeps: vec![lunacy::model::Substep {
                job: "Build".into(),
                job_id: "build".into(),
                name: "Test".into(),
                status: lunacy::model::StepStatus::Success,
                duration_ms: Some(5),
            }],
        }],
    );
    run.trigger_reason = Some("contract test".into());
    run.git_ref = Some("master".into());
    run.status = lunacy::model::RunStatus::Success;
    run.finished_at = Some(run.started_at + 1);
    lunacy::model::persist_run(&s.state_dir, &run).unwrap();

    let get = |path: &str| {
        let r = request(s.port, "GET", path, None, None);
        assert_eq!(r.status, 200, "{path}: {}", r.body);
        r.body
    };

    let projects: Vec<wire::Project> = decode("/api/projects", &get("/api/projects"));
    assert_eq!(projects[0].name, "demo");
    let project: wire::Project = decode("/api/projects/demo", &get("/api/projects/demo"));
    assert_eq!(
        project.last_run.as_ref().map(|r| r.id.as_str()),
        Some(run.id.as_str())
    );
    let runs: Vec<wire::Run> = decode("/api/projects/demo/runs", &get("/api/projects/demo/runs"));
    assert_eq!(runs.len(), 1);
    let got: wire::Run = decode("/api/runs/{id}", &get(&format!("/api/runs/{}", run.id)));
    assert_eq!(got.steps[0].substeps[0].job_id, "build");
    assert_eq!(got.trigger_reason.as_deref(), Some("contract test"));
    let _: wire::Health = decode("/api/health", &get("/api/health"));
    let _: wire::SystemInfo = decode("/api/system", &get("/api/system"));
    let _: wire::DeployChecksReport = decode("/api/deploy/checks", &get("/api/deploy/checks"));
}
