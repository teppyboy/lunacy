use super::Github;
use crate::config::GithubActionsCfg;
use crate::model::RunStatus;
use anyhow::{anyhow, ensure, Context, Result};
use serde_json::Value;
use std::path::Path;
use std::time::Duration;
use ureq::http::{Response, Uri};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionsRun {
    pub id: u64,
    pub workflow_id: u64,
    pub attempt: u64,
    pub sha: String,
    pub branch: String,
    pub created_at: u64,
}

impl ActionsRun {
    pub fn history_id(&self, project: &str) -> String {
        let id = format!("{project}-{}-gh-{}", self.created_at, self.id);
        if self.attempt == 1 {
            id
        } else {
            format!("{id}-attempt-{}", self.attempt)
        }
    }
}

#[derive(Debug)]
pub struct WorkflowUpdate {
    pub run: ActionsRun,
    pub status: RunStatus,
    pub subject: String,
    pub finished_at: Option<u64>,
    pub deploy: bool,
}

fn timestamp(value: &Value) -> Option<u64> {
    value
        .as_str()?
        .parse::<jiff::Timestamp>()
        .ok()?
        .as_second()
        .try_into()
        .ok()
}

fn observation(body: &Value, repo: &str, cfg: &GithubActionsCfg) -> Option<WorkflowUpdate> {
    let run = matching_run(body, repo, cfg)?;
    let status = match body["status"].as_str()? {
        "queued" | "requested" | "waiting" | "pending" => RunStatus::Queued,
        "in_progress" => RunStatus::InProgress,
        "completed" => match body["conclusion"].as_str()? {
            "success" => RunStatus::Success,
            "cancelled" | "skipped" | "stale" => RunStatus::Cancelled,
            _ => RunStatus::Failure,
        },
        _ => return None,
    };
    let subject = body["head_commit"]["message"]
        .as_str()
        .or_else(|| body["display_title"].as_str())
        .unwrap_or_default()
        .lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take(256)
        .collect();
    Some(WorkflowUpdate {
        run,
        status,
        subject,
        finished_at: timestamp(&body["updated_at"]).filter(|_| status.is_final()),
        deploy: false,
    })
}

fn trusted(body: &Value, repo: &str, cfg: &GithubActionsCfg) -> Option<ActionsRun> {
    if body["status"] != "completed" || body["conclusion"] != "success" {
        return None;
    }
    matching_run(body, repo, cfg)
}

fn matching_run(body: &Value, repo: &str, cfg: &GithubActionsCfg) -> Option<ActionsRun> {
    let branch = body["head_branch"].as_str()?;
    let sha = body["head_sha"].as_str()?;
    if body["event"] != "push"
        || body["id"].as_u64()? == 0
        || body["run_attempt"].as_u64()? == 0
        || body["path"] != format!(".github/workflows/{}", cfg.workflow)
        || !body["repository"]["full_name"]
            .as_str()?
            .eq_ignore_ascii_case(repo)
        || !body["head_repository"]["full_name"]
            .as_str()?
            .eq_ignore_ascii_case(repo)
        || !cfg.deploy_refs.iter().any(|r| r == branch)
        || sha.len() != 40
        || !crate::git::is_valid_sha(sha)
    {
        return None;
    }
    Some(ActionsRun {
        id: body["id"].as_u64()?,
        workflow_id: body["workflow_id"].as_u64()?,
        sha: sha.into(),
        branch: branch.into(),
        attempt: body["run_attempt"].as_u64()?,
        created_at: if body["run_attempt"] == 1 {
            timestamp(&body["created_at"]).unwrap_or_default()
        } else {
            timestamp(&body["run_started_at"])?
        },
    })
}

fn segment(s: &str) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            write!(out, "%{b:02X}").unwrap();
        }
    }
    out
}

// Never format transport errors directly: they may contain a signed download URL.
fn download_error(err: &ureq::Error) -> anyhow::Error {
    match err {
        ureq::Error::BodyExceedsLimit(bytes) => {
            anyhow!("Download exceeds remaining compressed size limit ({bytes} bytes)")
        }
        ureq::Error::StatusCode(code) => anyhow!("GitHub artifact download returned HTTP {code}"),
        ureq::Error::Timeout(_) => anyhow!("Artifact download timed out"),
        ureq::Error::Io(e) => anyhow!("Artifact download interrupted ({:?})", e.kind()),
        _ => anyhow!("Artifact download failed"),
    }
}

impl Github {
    fn actions_get(&self, repo: &str, path: &str) -> Result<Response<ureq::Body>> {
        self.actions_request(repo, path)?
            .call()
            .map_err(|_| anyhow!("GitHub Actions request failed"))
    }

    fn actions_request(
        &self,
        repo: &str,
        path: &str,
    ) -> Result<ureq::RequestBuilder<ureq::typestate::WithoutBody>> {
        let token = self
            .bearer(repo)
            .map_err(|_| anyhow!("GitHub Actions authentication failed"))?;
        Ok(self
            .agent
            .get(format!("{}/repos/{repo}/{path}", self.api_url))
            .header("User-Agent", "lunacy")
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header("Authorization", format!("Bearer {token}"))
            .config()
            .max_redirects(0)
            .build())
    }

    fn actions_json(&self, repo: &str, path: &str) -> Result<Value> {
        let mut response = self.actions_get(repo, path)?;
        ensure!(
            response.status() == 200,
            "GitHub Actions API returned HTTP {}",
            response.status()
        );
        response
            .body_mut()
            .with_config()
            .limit(16 << 20)
            .read_json()
            .map_err(|_| anyhow!("Invalid or oversized GitHub Actions response"))
    }

    fn branch_head(&self, repo: &str, branch: &str) -> Result<String> {
        let body = self.actions_json(repo, &format!("branches/{}", segment(branch)))?;
        Ok(body["commit"]["sha"]
            .as_str()
            .context("Missing GitHub branch head")?
            .into())
    }

    pub fn failed_action(
        &self,
        repo: &str,
        cfg: &GithubActionsCfg,
        id: u64,
    ) -> Result<Option<ActionsRun>> {
        let body = self.actions_json(repo, &format!("actions/runs/{id}"))?;
        let Some(run) = matching_run(&body, repo, cfg) else {
            return Ok(None);
        };
        Ok((run.id == id
            && body["status"] == "completed"
            && matches!(body["conclusion"].as_str(), Some("failure" | "timed_out"))
            && self.branch_head(repo, &run.branch)? == run.sha)
            .then_some(run))
    }

    pub fn rerun_workflow(&self, repo: &str, id: u64) -> Result<u16> {
        let token = self.bearer(repo)?;
        let response = self
            .agent
            .post(format!(
                "{}/repos/{repo}/actions/runs/{id}/rerun",
                self.api_url
            ))
            .header("Authorization", format!("Bearer {token}"))
            .header("User-Agent", "lunacy")
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .config()
            .max_redirects(0)
            .build()
            .send("")
            .map_err(|_| anyhow!("Workflow retry request failed"))?;
        Ok(response.status().as_u16())
    }

    pub fn verified_action(
        &self,
        repo: &str,
        cfg: &GithubActionsCfg,
        id: u64,
    ) -> Result<Option<ActionsRun>> {
        let body = self.actions_json(repo, &format!("actions/runs/{id}"))?;
        let Some(run) = trusted(&body, repo, cfg) else {
            return Ok(None);
        };
        Ok((run.id == id && self.branch_head(repo, &run.branch)? == run.sha).then_some(run))
    }

    pub fn workflow_update(
        &self,
        repo: &str,
        cfg: &GithubActionsCfg,
        id: u64,
    ) -> Result<Vec<WorkflowUpdate>> {
        let body = self.actions_json(repo, &format!("actions/runs/{id}"))?;
        let Some(mut update) = observation(&body, repo, cfg).filter(|u| u.run.id == id) else {
            return Ok(vec![]);
        };
        update.deploy = update.status == RunStatus::Success
            && self.branch_head(repo, &update.run.branch)? == update.run.sha;
        Ok(vec![update])
    }

    pub fn poll_actions(&self, repo: &str, cfg: &GithubActionsCfg) -> Result<Vec<WorkflowUpdate>> {
        let mut updates = Vec::new();
        for branch in &cfg.deploy_refs {
            if let Err(e) = self.poll_branch(repo, cfg, branch, &mut updates) {
                log::warn!("Actions polling failed for {branch}: {e}");
            }
        }
        updates.sort_by_key(|u| (u.run.created_at, u.run.id));
        Ok(updates)
    }

    fn poll_branch(
        &self,
        repo: &str,
        cfg: &GithubActionsCfg,
        branch: &str,
        updates: &mut Vec<WorkflowUpdate>,
    ) -> Result<()> {
        let head = self.branch_head(repo, branch)?;
        for page in 1..=10 {
            let body = self.actions_json(
                repo,
                &format!(
                    "actions/workflows/{}/runs?branch={}&event=push&per_page=100&page={page}",
                    segment(&cfg.workflow),
                    segment(branch)
                ),
            )?;
            let items = body["workflow_runs"]
                .as_array()
                .context("Missing GitHub workflow runs")?;
            let mut found = false;
            for mut update in items
                .iter()
                .filter_map(|v| observation(v, repo, cfg))
                .filter(|u| u.run.branch == branch)
            {
                if update.run.sha == head && !found {
                    found = true;
                    update.deploy = update.status == RunStatus::Success;
                }
                updates.push(update);
            }
            if found || items.len() < 100 {
                break;
            }
        }
        Ok(())
    }

    fn artifact_zip(&self, repo: &str, id: u64, limit: u64) -> Result<Vec<u8>> {
        let mut delays = [250, 500].into_iter();
        loop {
            let err = match self.artifact_attempt(repo, id, limit) {
                Ok(bytes) => return Ok(bytes),
                Err(err) => err,
            };
            let Some(source) = err.downcast_ref::<ureq::Error>() else {
                return Err(err);
            };
            let Some(delay) = delays.next() else {
                return Err(download_error(source));
            };
            if !matches!(
                source,
                ureq::Error::Timeout(_)
                    | ureq::Error::Io(_)
                    | ureq::Error::ConnectionFailed
                    | ureq::Error::HostNotFound
                    | ureq::Error::StatusCode(408 | 500 | 502..=504)
            ) {
                return Err(download_error(source));
            }
            std::thread::sleep(Duration::from_millis(delay));
        }
    }

    fn artifact_attempt(&self, repo: &str, id: u64, limit: u64) -> Result<Vec<u8>> {
        let mut response = self
            .actions_request(repo, &format!("actions/artifacts/{id}/zip"))?
            .call()?;
        if response.status() == 302 {
            // Signed storage URL: never forward credentials or log the URL, even on failure.
            let uri = response
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<Uri>().ok())
                .context("Invalid GitHub artifact redirect")?;
            ensure!(
                uri.scheme_str() == Some("https")
                    && uri.authority().is_some_and(|a| !a.as_str().contains('@')),
                "Unsafe GitHub artifact redirect"
            );
            response = self
                .agent
                .get(uri)
                .config()
                .timeout_global(Some(Duration::from_secs(3600)))
                .timeout_connect(Some(Duration::from_secs(30)))
                .timeout_per_read(Some(Duration::from_secs(90)))
                .max_redirects(0)
                .build()
                .call()?;
        }
        if response.status() != 200 {
            return Err(ureq::Error::StatusCode(response.status().as_u16()).into());
        }
        Ok(response
            .body_mut()
            .with_config()
            .limit(limit)
            .read_to_vec()?)
    }

    pub fn download_actions(
        &self,
        repo: &str,
        cfg: &GithubActionsCfg,
        run: &ActionsRun,
        dest: &Path,
    ) -> Result<()> {
        ensure!(
            self.verified_action(repo, cfg, run.id)?.as_ref() == Some(run),
            "GitHub Actions run no longer trusted"
        );
        let mut ids = std::collections::HashMap::new();
        let mut advertised = 0u64;
        for page in 1..=10 {
            let body = self.actions_json(
                repo,
                &format!("actions/runs/{}/artifacts?per_page=100&page={page}", run.id),
            )?;
            let items = body["artifacts"]
                .as_array()
                .context("Missing GitHub artifacts")?;
            for item in items {
                let Some(name) = cfg
                    .artifacts
                    .iter()
                    .find(|n| item["name"].as_str() == Some(n.as_str()))
                else {
                    continue;
                };
                // The artifacts endpoint spans all attempts of a workflow run.
                if run.attempt > 1
                    && timestamp(&item["created_at"]).context("Missing retry artifact timestamp")?
                        <= run.created_at
                {
                    continue;
                }
                ensure!(item["expired"] == false, "Expired GitHub artifact");
                let id = item["id"].as_u64().context("Missing GitHub artifact ID")?;
                let size = item["size_in_bytes"]
                    .as_u64()
                    .context("Missing GitHub artifact size")?;
                let digest = match &item["digest"] {
                    Value::Null => None,
                    Value::String(s) => Some(s.clone()),
                    _ => anyhow::bail!("Invalid GitHub artifact digest"),
                };
                ensure!(
                    ids.insert(name, (id, size, digest)).is_none(),
                    "Ambiguous GitHub artifact name"
                );
                advertised = advertised.saturating_add(size);
            }
            if items.len() < 100 || body["total_count"].as_u64() == Some(page * 100) {
                break;
            }
            ensure!(page < 10, "Too many GitHub artifacts");
        }
        let mut compressed = 128 << 20;
        let mut remaining = 512 << 20;
        let (mut entries, mut paths) = (10_000, 20_000);
        ensure!(
            advertised <= compressed,
            "GitHub artifacts exceed compressed size limit"
        );
        ensure!(
            ids.len() == cfg.artifacts.len(),
            "Missing configured GitHub artifact"
        );
        for name in &cfg.artifacts {
            ensure!(
                !name.contains(['/', '\\', ':'])
                    && Path::new(name).file_name() == Some(name.as_ref()),
                "Unsafe GitHub artifact name"
            );
            let (id, size, digest) = &ids[name];
            let bytes = self
                .artifact_zip(repo, *id, compressed.min(*size))
                .with_context(|| format!("Downloading {name}"))?;
            ensure!(
                bytes.len() as u64 == *size,
                "GitHub artifact size mismatch: {name}"
            );
            if let Some(expected) = digest {
                use sha2::{Digest, Sha256};
                use std::fmt::Write;
                let mut actual = String::from("sha256:");
                for byte in Sha256::digest(&bytes) {
                    write!(actual, "{byte:02x}")?;
                }
                ensure!(
                    actual.eq_ignore_ascii_case(expected),
                    "GitHub artifact digest mismatch: {name}"
                );
            }
            compressed -= bytes.len() as u64;
            crate::archive::extract_bounded(
                &bytes,
                &dest.join(name),
                &mut remaining,
                &mut entries,
                &mut paths,
            )?;
        }
        ensure!(
            self.verified_action(repo, cfg, run.id)?.as_ref() == Some(run),
            "GitHub Actions run changed during download"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{GithubCfg, GithubMode};
    use serde_json::json;
    use std::io::{BufRead, BufReader, Write};

    fn cfg() -> GithubActionsCfg {
        GithubActionsCfg {
            workflow: "build.yml".into(),
            artifacts: vec!["dist".into()],
            deploy_refs: vec!["master".into()],
        }
    }
    fn run() -> Value {
        json!({"id":7,"workflow_id":9,"head_sha":"a".repeat(40),"head_branch":"master","event":"push","status":"completed","conclusion":"success","run_attempt":1,"path":".github/workflows/build.yml","repository":{"full_name":"o/r"},"head_repository":{"full_name":"O/R"}})
    }
    fn mock(replies: Vec<(&'static str, Value)>) -> Github {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for (path, body) in replies {
                let (mut stream, _) = listener.accept().unwrap();
                let lines: Vec<_> = BufReader::new(&stream)
                    .lines()
                    .map(|line| line.unwrap())
                    .take_while(|l| !l.is_empty())
                    .collect();
                assert!(lines[0].contains(path), "{}", lines[0]);
                assert!(lines
                    .iter()
                    .any(|l| l.eq_ignore_ascii_case("authorization: Bearer ghp_test")));
                if let Some(raw) = body.as_str().filter(|s| s.starts_with("HTTP/")) {
                    stream.write_all(raw.as_bytes()).unwrap();
                    continue;
                }
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.to_string().len()
                )
                .unwrap();
            }
        });
        Github::new(&GithubCfg {
            mode: Some(GithubMode::Status),
            token: Some("ghp_test".into()),
            token_file: None,
            api_url: Some(format!("http://{addr}")),
            webhook_secret: None,
            webhook_secret_file: None,
            app: None,
        })
        .unwrap()
    }
    #[test]
    fn artifact_restarts_after_transient_status_and_truncated_body() {
        let path = "/actions/artifacts/42/zip";
        let gh = mock(vec![
            (
                path,
                json!("HTTP/1.1 503 Busy\r\nConnection: close\r\n\r\n"),
            ),
            (
                path,
                json!("HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\na"),
            ),
            (path, json!(1234)),
        ]);
        assert_eq!(gh.artifact_zip("o/r", 42, 4).unwrap(), b"1234");
    }

    #[test]
    fn artifact_rejects_unsafe_redirect_without_disclosing_signature() {
        let gh = mock(vec![(
            "/actions/artifacts/42/zip",
            json!("HTTP/1.1 302 Found\r\nLocation: http://example.org/?sig=secret\r\nConnection: close\r\n\r\n"),
        )]);
        let err = gh.artifact_zip("o/r", 42, 4).unwrap_err();
        assert_eq!(format!("{err:#}"), "Unsafe GitHub artifact redirect");
    }

    #[test]
    fn rejects_untrusted_runs() {
        for (field, value) in [
            ("event", json!("pull_request")),
            ("run_attempt", json!(2)),
            ("head_repository", json!({"full_name":"fork/r"})),
            ("repository", Value::Null),
            ("status", json!("queued")),
            ("conclusion", json!("failure")),
            ("path", json!(".github/workflows/other.yml")),
            ("head_branch", json!("other")),
        ] {
            let mut body = run();
            body[field] = value;
            assert!(trusted(&body, "o/r", &cfg()).is_none(), "{field}");
        }
    }
    #[test]
    fn rechecks_branch_before_download() {
        let gh = mock(vec![
            ("/actions/runs/7", run()),
            ("/branches/master", json!({"commit":{"sha":"a".repeat(40)}})),
            ("/actions/runs/7", run()),
            ("/branches/master", json!({"commit":{"sha":"b".repeat(40)}})),
        ]);
        let run = gh.verified_action("o/r", &cfg(), 7).unwrap().unwrap();
        let dir = tempfile::tempdir().unwrap();
        assert!(gh
            .download_actions("o/r", &cfg(), &run, dir.path())
            .unwrap_err()
            .to_string()
            .contains("no longer trusted"));
    }
    #[test]
    fn artifact_checks_metadata_before_extraction() {
        for (size, expected) in [(5, "size mismatch"), (4, "digest mismatch")] {
            let gh = mock(vec![
                ("/actions/runs/7", run()),
                ("/branches/master", json!({"commit":{"sha":"a".repeat(40)}})),
                (
                    "/runs/7/artifacts?",
                    json!({"artifacts":[{"id":42,"name":"dist","expired":false,"size_in_bytes":size,"digest":format!("sha256:{}", "0".repeat(64))}]}),
                ),
                ("/actions/artifacts/42/zip", json!(1234)),
            ]);
            let dir = tempfile::tempdir().unwrap();
            let err = gh
                .download_actions(
                    "o/r",
                    &cfg(),
                    &trusted(&run(), "o/r", &cfg()).unwrap(),
                    dir.path(),
                )
                .unwrap_err();
            assert!(err.to_string().contains(expected), "{err:#}");
        }
    }

    #[test]
    fn rejects_oversized_artifacts_before_download() {
        let gh = mock(vec![
            ("/actions/runs/7", run()),
            ("/branches/master", json!({"commit":{"sha":"a".repeat(40)}})),
            (
                "/runs/7/artifacts?",
                json!({"artifacts":[{"id":42,"name":"dist","expired":false,"size_in_bytes":134217729}]}),
            ),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let err = gh
            .download_actions(
                "o/r",
                &cfg(),
                &trusted(&run(), "o/r", &cfg()).unwrap(),
                dir.path(),
            )
            .unwrap_err();
        assert!(err.to_string().contains("compressed size limit"));
    }
    #[test]
    fn poll_records_remote_history_without_deploying_stale_or_failed_runs() {
        let mut items = vec![];
        for (id, status, conclusion) in [
            (10, "queued", None),
            (9, "in_progress", None),
            (8, "completed", Some("cancelled")),
            (7, "completed", Some("failure")),
            (6, "completed", Some("success")),
        ] {
            let mut v = run();
            v["id"] = json!(id);
            v["status"] = json!(status);
            v["conclusion"] = json!(conclusion);
            if id != 10 {
                v["head_sha"] = json!("b".repeat(40));
            }
            items.push(v);
        }
        let gh = mock(vec![
            ("/branches/master", json!({"commit":{"sha":"a".repeat(40)}})),
            (
                "/runs?branch=master&event=push&per_page=100&page=1",
                json!({"workflow_runs":items}),
            ),
        ]);
        let rows = gh.poll_actions("o/r", &cfg()).unwrap();
        assert!(rows.iter().all(|u| !u.deploy));
        assert_eq!(
            rows.iter().map(|u| u.status).collect::<Vec<_>>(),
            [
                RunStatus::Success,
                RunStatus::Failure,
                RunStatus::Cancelled,
                RunStatus::InProgress,
                RunStatus::Queued
            ]
        );
    }

    #[test]
    fn polls_next_page_for_current_head() {
        let gh = mock(vec![
            ("/branches/master", json!({"commit":{"sha":"a".repeat(40)}})),
            (
                "page=1 ",
                json!({"total_count":101,"workflow_runs":vec![Value::Null;100]}),
            ),
            (
                "page=2 ",
                json!({"total_count":101,"workflow_runs":[run()]}),
            ),
        ]);
        assert_eq!(
            gh.poll_actions("o/r", &cfg())
                .unwrap()
                .into_iter()
                .filter(|u| u.deploy)
                .map(|u| u.run)
                .collect::<Vec<_>>(),
            vec![trusted(&run(), "o/r", &cfg()).unwrap()]
        );
    }
}
