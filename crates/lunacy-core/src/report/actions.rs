use super::Github;
use crate::config::GithubActionsCfg;
use anyhow::{anyhow, ensure, Context, Result};
use serde_json::Value;
use std::path::Path;
use std::time::Duration;
use ureq::http::{Response, Uri};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionsRun {
    pub id: u64,
    pub workflow_id: u64,
    pub sha: String,
    pub branch: String,
}

fn trusted(body: &Value, repo: &str, cfg: &GithubActionsCfg) -> Option<ActionsRun> {
    let branch = body["head_branch"].as_str()?;
    let sha = body["head_sha"].as_str()?;
    if body["event"] != "push"
        || body["status"] != "completed"
        || body["conclusion"] != "success"
        || body["run_attempt"] != 1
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

impl Github {
    fn actions_get(&self, repo: &str, path: &str) -> Result<Response<ureq::Body>> {
        let token = self
            .bearer(repo)
            .map_err(|_| anyhow!("GitHub Actions authentication failed"))?;
        self.agent
            .get(format!("{}/repos/{repo}/{path}", self.api_url))
            .header("User-Agent", "lunacy")
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header("Authorization", format!("Bearer {token}"))
            .config()
            .max_redirects(0)
            .build()
            .call()
            .map_err(|_| anyhow!("GitHub Actions request failed"))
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

    pub fn poll_actions(&self, repo: &str, cfg: &GithubActionsCfg) -> Result<Vec<ActionsRun>> {
        let mut runs = Vec::new();
        for branch in &cfg.deploy_refs {
            match self.poll_branch(repo, cfg, branch) {
                Ok(Some(run)) => runs.push(run),
                Ok(None) => (),
                Err(e) => log::warn!("Actions polling failed for {branch}: {e}"),
            }
        }
        Ok(runs)
    }

    fn poll_branch(
        &self,
        repo: &str,
        cfg: &GithubActionsCfg,
        branch: &str,
    ) -> Result<Option<ActionsRun>> {
        let head = self.branch_head(repo, branch)?;
        // GitHub caps filtered workflow searches at 1,000 results.
        for page in 1..=10 {
            let body=self.actions_json(repo,&format!("actions/workflows/{}/runs?branch={}&head_sha={}&event=push&status=success&per_page=100&page={page}",segment(&cfg.workflow),segment(branch),segment(&head)))?;
            let items = body["workflow_runs"]
                .as_array()
                .context("Missing GitHub workflow runs")?;
            if let Some(run) = items
                .iter()
                .filter_map(|v| trusted(v, repo, cfg))
                .find(|r| r.branch == branch && r.sha == head)
            {
                return Ok(Some(run));
            }
            if items.len() < 100 {
                break;
            }
        }
        Ok(None)
    }

    fn artifact_zip(&self, repo: &str, id: u64, limit: u64) -> Result<Vec<u8>> {
        let mut response = self.actions_get(repo, &format!("actions/artifacts/{id}/zip"))?;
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
                .timeout_global(Some(Duration::from_secs(120)))
                .max_redirects(0)
                .build()
                .call()
                .map_err(|_| anyhow!("GitHub artifact download failed"))?;
        }
        ensure!(
            response.status() == 200,
            "GitHub artifact download returned HTTP {}",
            response.status()
        );
        response
            .body_mut()
            .with_config()
            .limit(limit)
            .read_to_vec()
            .map_err(|_| {
                anyhow!("GitHub artifact download failed or exceeded compressed size limit")
            })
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
                ensure!(item["expired"] == false, "Expired GitHub artifact");
                let id = item["id"].as_u64().context("Missing GitHub artifact ID")?;
                ensure!(
                    ids.insert(name, id).is_none(),
                    "Ambiguous GitHub artifact name"
                );
                advertised = advertised.saturating_add(
                    item["size_in_bytes"]
                        .as_u64()
                        .context("Missing GitHub artifact size")?,
                );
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
            let bytes = self.artifact_zip(repo, ids[name], compressed)?;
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
            gh.poll_actions("o/r", &cfg()).unwrap(),
            vec![trusted(&run(), "o/r", &cfg()).unwrap()]
        );
    }
}
