//! The pipeline: checkout, CI steps, then deploy steps when CI passed.

use crate::act::{self, ActCachePlan, ActPlan, ActProgress};
use crate::config::{Checkout, Config, Os, ProjectCfg, StepCfg, StepKind};
use crate::discord::Discord;
use crate::exec::{self, ExecSpec, LineSink, Outcome};
use crate::git;
use crate::model::{
    now_secs, persist_run, run_log_path, short_sha, Phase, Run, RunStatus, Step, StepStatus,
    Substep, Trigger,
};
use crate::report::{CheckHandle, Github, PhaseReporter, Throttle};
use anyhow::{Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tempfile::TempDir;

/// Pull request metadata passed into a CI-only PR pipeline run.
#[derive(Debug, Clone)]
pub struct PrContext {
    pub number: u64,
    pub title: String,
    pub head_ref: String,
    pub base_ref: String,
    pub base_sha: String,
}

/// Full specification for a single pipeline execution.
#[derive(Debug, Clone)]
pub struct RunSpec {
    pub sha: String,
    pub trigger: Trigger,
    pub git_ref: String,
    pub pr: Option<PrContext>,
    pub deploy_only: bool,
    pub force_deploy: bool,
    pub action: Option<crate::report::ActionsRun>,
    pub trigger_reason: Option<String>,
}

/// True if a step references `LUNACY_CI_DIR` in its script, env, args, or cwd.
pub fn step_references_ci_dir(step: &StepCfg) -> bool {
    step.run
        .as_deref()
        .is_some_and(|r| r.contains("LUNACY_CI_DIR"))
        || step.env.values().any(|v| v.contains("LUNACY_CI_DIR"))
        || step.args.iter().any(|a| a.contains("LUNACY_CI_DIR"))
        || step
            .cwd
            .as_ref()
            .is_some_and(|c| c.to_string_lossy().contains("LUNACY_CI_DIR"))
}

/// True when any active deploy step on `os` references `LUNACY_CI_DIR`.
pub fn deploy_needs_ci_dir(project: &ProjectCfg, os: Os) -> bool {
    project
        .deploy
        .iter()
        .filter(|s| s.applies_to(os))
        .any(step_references_ci_dir)
}

/// True when `git_ref` refers to the project's default watched branch (not a PR or tag).
pub fn is_default_branch_ref(project: &ProjectCfg, git_ref: &str) -> bool {
    let trimmed = git_ref.strip_prefix("refs/heads/").unwrap_or(git_ref);
    !git_ref.starts_with("tags/") && !git_ref.starts_with("refs/tags/") && trimmed == project.branch
}

/// Callback receiving `(step_index, chunk)` for every live log chunk appended to a step's log.
pub type LogChunkCallback = Arc<dyn Fn(usize, &str) + Send + Sync>;

/// Everything a pipeline needs from the daemon.
pub struct Ctx<'a> {
    pub cfg: &'a Config,
    pub state_dir: &'a Path,
    pub os: Os,
    pub github: Option<&'a Github>,
    /// Called on every step transition so the API shows live progress.
    pub on_update: &'a (dyn Fn(&Run) + Send + Sync),
    /// Global act lock base path (`act.lock` for slot 0, `act.lock.{i}` for slot `i > 0`).
    pub act_lock: &'a Path,
    /// Optional cancellation flag; when set to `true`, the pipeline aborts promptly.
    pub cancel: Option<&'a AtomicBool>,
    /// Optional live log-chunk callback for streaming step output (e.g. over WebSockets).
    pub on_log_chunk: Option<LogChunkCallback>,
    /// Optional per-project deploy serialization lock (prevents concurrent deploys on one project).
    pub deploy_lock: Option<&'a Mutex<()>>,
    /// Optional per-project Git mutex serializing fetches and worktree mutations on `project.repo_path`.
    pub repo_git_lock: Option<&'a Mutex<()>>,
    /// Per-project concurrent run slot (`0` for the first/only concurrent run; `> 0` isolates project volumes).
    pub project_run_slot: usize,
}

enum DeployLockOutcome<'a> {
    Acquired(Option<std::sync::MutexGuard<'a, ()>>),
    Cancelled,
    TimedOut,
}

fn acquire_deploy_lock<'a>(
    lock: Option<&'a Mutex<()>>,
    cancel: Option<&AtomicBool>,
    deadline: Option<Instant>,
) -> DeployLockOutcome<'a> {
    let Some(lock) = lock else {
        return DeployLockOutcome::Acquired(None);
    };
    loop {
        if cancel.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
            return DeployLockOutcome::Cancelled;
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return DeployLockOutcome::TimedOut;
        }
        match lock.try_lock() {
            Ok(guard) => return DeployLockOutcome::Acquired(Some(guard)),
            Err(std::sync::TryLockError::Poisoned(p)) => {
                return DeployLockOutcome::Acquired(Some(p.into_inner()));
            }
            Err(std::sync::TryLockError::WouldBlock) => {
                let sleep_for = match deadline {
                    Some(d) => d
                        .saturating_duration_since(Instant::now())
                        .min(Duration::from_millis(50)),
                    None => Duration::from_millis(50),
                };
                if sleep_for.is_zero() {
                    return DeployLockOutcome::TimedOut;
                }
                std::thread::sleep(sleep_for);
            }
        }
    }
}

fn is_cancelled(ctx: &Ctx<'_>) -> bool {
    ctx.cancel.is_some_and(|flag| flag.load(Ordering::SeqCst))
}

/// Held for the lifetime of a checkout; a `worktree` is pruned on drop.
struct CheckedOut<'a> {
    workdir: PathBuf,
    /// `(repo, worktree path, temp dir)`; dropped after `Drop::drop` runs.
    worktree: Option<(PathBuf, PathBuf, TempDir)>,
    git_lock: Option<&'a Mutex<()>>,
}

impl Drop for CheckedOut<'_> {
    fn drop(&mut self) {
        if let Some((repo, path, _tmp)) = &self.worktree {
            let _guard = self
                .git_lock
                .map(|m| m.lock().unwrap_or_else(|e| e.into_inner()));
            // Unregister and delete the tree while its temp dir still exists.
            git::remove_worktree(repo, path);
        }
    }
}

/// Unique worktree leaf directory name per run so Git's `.git/worktrees/<leaf>` admin
/// entry never collides across concurrent worktrees of the same repository.
fn worktree_leaf_name(run_id: &str) -> String {
    let safe: String = run_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if safe.is_empty() {
        "tree".to_string()
    } else {
        format!("tree-{safe}")
    }
}

fn prepare_checkout<'a>(
    project: &ProjectCfg,
    sha: &str,
    run_id: &str,
    checkout_mode: Checkout,
    ctx: &Ctx<'a>,
    deadline: Option<Instant>,
) -> Result<CheckedOut<'a>> {
    let repo = &project.repo_path;
    let git_lock = ctx.repo_git_lock;
    let state_dir = ctx.state_dir;
    match checkout_mode {
        Checkout::None => Ok(CheckedOut {
            workdir: repo.clone(),
            worktree: None,
            git_lock,
        }),
        Checkout::InPlace => {
            for attempt in 1..=3 {
                let result = {
                    let _guard = git_lock.map(|m| m.lock().unwrap_or_else(|e| e.into_inner()));
                    anyhow::ensure!(!is_cancelled(ctx), "checkout cancelled");
                    anyhow::ensure!(
                        deadline.is_none_or(|d| Instant::now() < d),
                        "checkout timed out"
                    );
                    git::sync_checkout(repo, &project.remote, &project.branch, sha)
                };
                match result {
                    Ok(()) => {
                        return Ok(CheckedOut {
                            workdir: repo.clone(),
                            worktree: None,
                            git_lock,
                        })
                    }
                    Err(e) if e.is::<git::DirtyCheckout>() => {}
                    Err(e) => {
                        return Err(e).with_context(|| format!("updating {}", repo.display()))
                    }
                }
                if attempt == 3 {
                    break;
                }
                log::warn!("[{run_id}] dirty checkout; retrying in {attempt}s");
                let until = Instant::now() + Duration::from_secs(attempt);
                while Instant::now() < until
                    && !is_cancelled(ctx)
                    && deadline.is_none_or(|d| Instant::now() < d)
                {
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
            log::warn!("[{run_id}] checkout still dirty after 3 attempts; using isolated worktree at {sha}");
            prepare_checkout(project, sha, run_id, Checkout::Worktree, ctx, deadline)
        }
        Checkout::Worktree => {
            let checkouts_dir = state_dir.join("checkouts");
            let _ = fs::create_dir_all(&checkouts_dir);
            let tmp = TempDir::new_in(&checkouts_dir)
                .or_else(|_| TempDir::new())
                .context("creating a temp dir for the worktree")?;
            let path = tmp.path().join(worktree_leaf_name(run_id));
            {
                let _guard = git_lock.map(|m| m.lock().unwrap_or_else(|e| e.into_inner()));
                anyhow::ensure!(!is_cancelled(ctx), "checkout cancelled");
                anyhow::ensure!(
                    deadline.is_none_or(|d| Instant::now() < d),
                    "checkout timed out"
                );
                git::add_worktree(repo, &path, sha)?;
            }
            Ok(CheckedOut {
                workdir: path.clone(),
                worktree: Some((repo.clone(), path, tmp)),
                git_lock,
            })
        }
    }
}

/// Run the whole pipeline for one commit on the default branch.
/// Step failures are results, not errors.
pub fn run_pipeline(ctx: &Ctx<'_>, project: &ProjectCfg, sha: &str, trigger: Trigger) -> Run {
    let spec = RunSpec {
        sha: sha.to_string(),
        trigger,
        git_ref: project.branch.clone(),
        pr: None,
        deploy_only: false,
        force_deploy: false,
        action: None,
        trigger_reason: None,
    };
    run_pipeline_spec(ctx, project, &spec)
}

fn deploy_target_summary(project: &ProjectCfg) -> String {
    if project.deploy_refs.is_empty() {
        project.branch.clone()
    } else {
        project.deploy_refs.join(", ")
    }
}

fn verified_action<'a>(
    ctx: &'a Ctx<'_>,
    project: &'a ProjectCfg,
    spec: &'a RunSpec,
    repo: Option<&'a str>,
) -> Result<Option<impl FnOnce() -> Result<TempDir> + 'a>> {
    let Some(cfg) = &project.github_actions else {
        anyhow::ensure!(spec.action.is_none(), "unexpected workflow run");
        return Ok(None);
    };
    let action = spec
        .action
        .as_ref()
        .context("verified workflow run required")?;
    anyhow::ensure!(
        !spec.force_deploy
            && !matches!(spec.trigger, Trigger::ForceDeploy)
            && spec.pr.is_none()
            && spec.sha == action.sha
            && spec.git_ref == action.branch
            && cfg.deploy_refs.contains(&action.branch)
            && project.deploy.iter().all(|s| s.kind == StepKind::Shell),
        "workflow run not eligible for deployment"
    );
    let gh = ctx.github.context("GitHub authentication required")?;
    let repo = repo.context("GitHub repository required")?;
    anyhow::ensure!(
        gh.verified_action(repo, cfg, action.id)?.as_ref() == Some(action),
        "workflow run no longer verified"
    );
    // Delay the download until the project deploy lock is held.
    Ok(Some(move || -> Result<TempDir> {
        let dir = TempDir::new()?;
        gh.download_actions(repo, cfg, action, dir.path())?;
        Ok(dir)
    }))
}

/// Run the pipeline for a full [`RunSpec`] (branch, PR, tag, or forced deploy).
#[allow(clippy::too_many_lines)]
pub fn run_pipeline_spec(ctx: &Ctx<'_>, project: &ProjectCfg, spec: &RunSpec) -> Run {
    let sha = spec.sha.as_str();
    let pipeline_deadline = project
        .timeout
        .map(|secs| Instant::now() + Duration::from_secs(secs));
    let subject = git::subject(&project.repo_path, sha);
    let steps: Vec<Step> = project
        .ci
        .iter()
        .map(|s| new_step(Phase::Ci, s))
        .chain(project.deploy.iter().map(|s| new_step(Phase::Deploy, s)))
        .collect();
    let mut run = Run::new(&project.name, sha, subject, spec.trigger, steps);
    if let Some(action) = &spec.action {
        let original = action.history_id(&project.name);
        if !matches!(spec.trigger, Trigger::Manual) {
            run.id.clone_from(&original);
            if action.created_at > 0 {
                run.started_at = action.created_at;
            }
        }
        if let Some(previous) = crate::model::find_run(ctx.state_dir, &project.name, &original) {
            if run.subject.is_empty() {
                run.subject = previous.subject;
            }
            if run.id == original {
                run.trigger = previous.trigger;
            }
        }
    }
    run.trigger_reason = crate::model::sanitize_trigger_reason(spec.trigger_reason.as_deref());
    if !spec.git_ref.is_empty() {
        run.git_ref = Some(spec.git_ref.clone());
    }
    run.deploy_only = spec.deploy_only;
    if let Some(pr) = &spec.pr {
        run.pr_number = Some(pr.number);
        run.pr_title = Some(pr.title.clone());
        run.pr_head_ref = Some(pr.head_ref.clone());
        run.pr_base_ref = Some(pr.base_ref.clone());
    }
    let repo = project.github_repo.clone().or_else(|| derive_repo(project));
    if let (Some(action), Some(repo)) = (&spec.action, &repo) {
        run.github_url = Some(format!(
            "https://github.com/{repo}/actions/runs/{}",
            action.id
        ));
    }
    (ctx.on_update)(&run);
    persist(ctx, &run);

    let discord = ctx.cfg.discord_for(project).and_then(|resolved| {
        Discord::from_resolved(&resolved)
            .map(|d| {
                d.with_public_url(
                    ctx.cfg
                        .server
                        .as_ref()
                        .and_then(|s| s.public_url.as_deref()),
                )
            })
            .ok()
            .map(|d| (Arc::new(d), resolved.notify_on_start))
    });
    if let Some((d, true)) = &discord {
        if let Err(e) = d.notify_start(&run, repo.as_deref()) {
            log::warn!("[{}] discord start notification failed: {e}", project.name);
        }
    }

    let source = match verified_action(ctx, project, spec, repo.as_deref()) {
        Ok(source) => source,
        Err(e) => {
            run.status = RunStatus::Error;
            run.failed_step = Some(format!("GitHub Actions: {e:#}"));
            for step in &mut run.steps {
                step.status = StepStatus::Skipped;
            }
            finish(ctx, &mut run, repo.as_deref(), discord.as_ref());
            return run;
        }
    };

    // PRs and non-default branches/tags ALWAYS run in an isolated git worktree so the
    // production checkout is never mutated.
    let isolated = spec.pr.is_some() || !is_default_branch_ref(project, &spec.git_ref);
    let checkout_mode = if isolated {
        Checkout::Worktree
    } else {
        project.checkout
    };

    let checkout =
        match prepare_checkout(project, sha, &run.id, checkout_mode, ctx, pipeline_deadline) {
            Ok(c) => c,
            Err(e) => {
                if is_cancelled(ctx) {
                    run.status = RunStatus::Cancelled;
                } else {
                    log::error!("[{}] checkout failed: {e:#}", project.name);
                    run.status = RunStatus::Error;
                    run.failed_step = Some(format!("checkout: {e:#}"));
                }
                for step in run.steps.iter_mut() {
                    step.status = StepStatus::Skipped;
                }
                finish(ctx, &mut run, repo.as_deref(), discord.as_ref());
                return run;
            }
        };
    if is_cancelled(ctx) {
        run.status = RunStatus::Cancelled;
        for step in run.steps.iter_mut() {
            step.status = StepStatus::Skipped;
        }
        drop(checkout);
        finish(ctx, &mut run, repo.as_deref(), discord.as_ref());
        return run;
    }

    let workdir = checkout.workdir.clone();
    let throttle = Throttle::default();
    // Created by the first act step, reused by every later step, removed at the end.
    let mut ci_dir: Option<PathBuf> = None;

    let needs_ci_dir = spec.deploy_only && deploy_needs_ci_dir(project, ctx.os);
    let allow_deploy = source.is_some()
        || spec.force_deploy
        || crate::config::matches_deploy_ref(project, &spec.git_ref, spec.pr.is_some());

    let skip_ci = source.is_some() || (spec.deploy_only && !needs_ci_dir);
    let mut step_checks = crate::report::StepChecks::default();
    let target = ctx
        .github
        .zip(repo.as_deref())
        .filter(|_| ctx.cfg.github_enabled_for(project));
    if let Some((gh, repo)) = target {
        for (phase, enabled) in [(Phase::Ci, !skip_ci), (Phase::Deploy, allow_deploy)] {
            if enabled {
                step_checks.queue(gh, &reporter_for(ctx, project, &run, phase, repo), &run);
            }
        }
    }
    if run.github_url.is_none() {
        run.github_url = step_checks.first_url.take();
    }
    let mut sync_checks = |run: &Run| {
        if let Some((gh, repo)) = target {
            step_checks.sync(gh, repo, run, ctx.state_dir);
        }
    };
    let ci_ok = if skip_ci {
        for step in run.steps.iter_mut().filter(|s| s.phase == Phase::Ci) {
            step.status = StepStatus::Skipped;
        }
        (ctx.on_update)(&run);
        persist(ctx, &run);
        true
    } else {
        if needs_ci_dir {
            log::info!(
                "[{}] deploy_only: active deploy step references LUNACY_CI_DIR; running act CI step(s) to produce build artifacts",
                project.name
            );
        }
        let ci_check = start_report(ctx, project, &run, repo.as_deref(), Phase::Ci);
        let ok = run_steps(
            ctx,
            project,
            spec,
            &mut run,
            Phase::Ci,
            &workdir,
            &mut ci_dir,
            &throttle,
            &ci_check,
            &mut sync_checks,
            repo.as_deref(),
            pipeline_deadline,
            needs_ci_dir,
        );
        finish_report(ctx, project, &run, &ci_check, Phase::Ci, repo.as_deref());

        ok
    };

    if !project.deploy.is_empty() {
        if !allow_deploy {
            let reason = match &spec.pr {
                Some(pr) => format!(
                    "PR #{} — CI only (deploy runs on {})",
                    pr.number,
                    deploy_target_summary(project)
                ),
                None => format!("Ref '{}' does not match deploy_refs", spec.git_ref),
            };
            log::info!("[{}] skipping deploy: {reason}", project.name);
            run.deploy_skipped_reason = Some(reason);
            for step in run.steps.iter_mut().filter(|s| s.phase == Phase::Deploy) {
                step.status = StepStatus::Skipped;
            }
            (ctx.on_update)(&run);
            persist(ctx, &run);
        } else if ci_ok && !is_cancelled(ctx) {
            match acquire_deploy_lock(ctx.deploy_lock, ctx.cancel, pipeline_deadline) {
                DeployLockOutcome::Acquired(_deploy_guard) => {
                    let deploy_check =
                        start_report(ctx, project, &run, repo.as_deref(), Phase::Deploy);
                    match source.map(|download| download()).transpose() {
                        Err(e) => {
                            run.status = RunStatus::Error;
                            run.failed_step = Some(format!("GitHub Actions artifacts: {e:#}"));
                            for step in run.steps.iter_mut().filter(|s| s.phase == Phase::Deploy) {
                                step.status = StepStatus::Skipped;
                            }
                        }
                        Ok(dir) => {
                            if let Some(dir) = &dir {
                                ci_dir = Some(dir.path().to_owned());
                            }
                            run_steps(
                                ctx,
                                project,
                                spec,
                                &mut run,
                                Phase::Deploy,
                                &workdir,
                                &mut ci_dir,
                                &throttle,
                                &deploy_check,
                                &mut sync_checks,
                                repo.as_deref(),
                                pipeline_deadline,
                                false,
                            );
                        }
                    }
                    finish_report(
                        ctx,
                        project,
                        &run,
                        &deploy_check,
                        Phase::Deploy,
                        repo.as_deref(),
                    );
                }
                DeployLockOutcome::Cancelled => {
                    run.status = RunStatus::Cancelled;
                    for step in run.steps.iter_mut().filter(|s| s.phase == Phase::Deploy) {
                        step.status = StepStatus::Skipped;
                    }
                    (ctx.on_update)(&run);
                    persist(ctx, &run);
                }
                DeployLockOutcome::TimedOut => {
                    if let Some(first_deploy) =
                        run.steps.iter().position(|s| s.phase == Phase::Deploy)
                    {
                        let name = run.steps[first_deploy].name.clone();
                        let secs = project.timeout.unwrap_or(0);
                        let log_path =
                            run_log_path(ctx.state_dir, &project.name, &run.id, first_deploy);
                        if let Some(parent) = log_path.parent() {
                            let _ = fs::create_dir_all(parent);
                        }
                        let msg = format!(
                            "[lunacy] pipeline timed out after {secs}s while waiting for project deploy lock\n"
                        );
                        let _ = fs::write(&log_path, &msg);
                        if let Some(cb) = &ctx.on_log_chunk {
                            cb(first_deploy, &msg);
                        }
                        set_step(&mut run, first_deploy, StepStatus::Timeout, Some(0), None);
                        run.failed_step = Some(name);
                        for step in run
                            .steps
                            .iter_mut()
                            .skip(first_deploy + 1)
                            .filter(|s| s.phase == Phase::Deploy)
                        {
                            step.status = StepStatus::Skipped;
                        }
                    }
                    (ctx.on_update)(&run);
                    persist(ctx, &run);
                }
            }
        } else {
            if ci_ok && is_cancelled(ctx) {
                run.status = RunStatus::Cancelled;
            }
            // CI failed or run was cancelled: deploy was never attempted.
            for step in run.steps.iter_mut().filter(|s| s.phase == Phase::Deploy) {
                step.status = StepStatus::Skipped;
            }
        }
    }

    sync_checks(&run);
    drop(checkout);
    cleanup_ci_dir(ctx.state_dir, &run.id);
    finish(ctx, &mut run, repo.as_deref(), discord.as_ref());
    run
}

/// The project's `owner/name` on GitHub: `github_repo`, else parsed from the remote URL.
pub fn resolve_github_repo(project: &ProjectCfg) -> Option<String> {
    project.github_repo.clone().or_else(|| derive_repo(project))
}

fn derive_repo(project: &ProjectCfg) -> Option<String> {
    git::remote_url(&project.repo_path, &project.remote)
        .as_deref()
        .and_then(crate::config::repo_from_remote)
}

fn new_step(phase: Phase, cfg: &StepCfg) -> Step {
    Step {
        phase,
        name: cfg.name.clone(),
        status: StepStatus::Pending,
        duration_ms: None,
        exit_code: None,
        kind: cfg.kind,
        substeps: Vec::new(),
    }
}

fn step_index(run: &Run, phase: Phase, name: &str) -> Option<usize> {
    run.steps
        .iter()
        .position(|s| s.phase == phase && s.name == name)
}

#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
fn run_steps(
    ctx: &Ctx<'_>,
    project: &ProjectCfg,
    spec: &RunSpec,
    run: &mut Run,
    phase: Phase,
    workdir: &Path,
    ci_dir: &mut Option<PathBuf>,
    throttle: &Throttle,
    check: &Option<CheckHandle>,
    sync_checks: &mut impl FnMut(&Run),
    repo: Option<&str>,
    pipeline_deadline: Option<Instant>,
    only_act: bool,
) -> bool {
    let steps: Vec<StepCfg> = match phase {
        Phase::Ci => project.ci.clone(),
        Phase::Deploy => project.deploy.clone(),
    };
    let mut notify = |run: &Run, i: usize| {
        sync_checks(run);
        publish(ctx, project, run, check, throttle, phase, i, repo);
    };
    let mut ok = true;

    for (i, step_cfg) in steps.iter().enumerate() {
        let Some(index) = step_index(run, phase, &step_cfg.name) else {
            continue;
        };

        if is_cancelled(ctx) {
            run.status = RunStatus::Cancelled;
            for remaining in &steps[i..] {
                if let Some(pos) = step_index(run, phase, &remaining.name) {
                    set_step(run, pos, StepStatus::Skipped, None, None);
                }
            }
            notify(run, i);
            return false;
        }

        if only_act && step_cfg.kind != StepKind::Act {
            set_step(run, index, StepStatus::Skipped, None, None);
            log::info!(
                "[{}] {} {}: skipped (deploy_only: only running act CI steps for LUNACY_CI_DIR)",
                project.name,
                phase.as_str(),
                step_cfg.name
            );
            notify(run, i);
            continue;
        }

        if !step_cfg.applies_to(ctx.os) {
            set_step(run, index, StepStatus::Skipped, None, None);
            log::info!(
                "[{}] {} {}: skipped (not for {})",
                project.name,
                phase.as_str(),
                step_cfg.name,
                ctx.os.as_str()
            );
            notify(run, i);
            continue;
        }

        let step_timeout =
            crate::config::resolve_step_timeout(&ctx.cfg.general, Some(project), step_cfg);
        let effective_timeout = match pipeline_deadline {
            Some(deadline) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    let secs = project.timeout.unwrap_or(0);
                    let log_path = run_log_path(ctx.state_dir, &project.name, &run.id, index);
                    if let Some(parent) = log_path.parent() {
                        let _ = fs::create_dir_all(parent);
                    }
                    let msg = format!("[lunacy] pipeline timed out after {secs}s\n");
                    let _ = fs::write(&log_path, &msg);
                    if let Some(cb) = &ctx.on_log_chunk {
                        cb(index, &msg);
                    }
                    set_step(run, index, StepStatus::Timeout, Some(0), None);
                    log::info!(
                        "[{}] {} {}: timeout (pipeline timed out after {}s)",
                        project.name,
                        phase.as_str(),
                        step_cfg.name,
                        secs
                    );
                    ok = false;
                    run.failed_step = Some(step_cfg.name.clone());
                    for later in &steps[i + 1..] {
                        if let Some(pos) = step_index(run, phase, &later.name) {
                            set_step(run, pos, StepStatus::Skipped, None, None);
                        }
                    }
                    notify(run, i);
                    break;
                }
                step_timeout.min(remaining)
            }
            None => step_timeout,
        };

        set_step(run, index, StepStatus::Running, None, None);
        notify(run, i);
        let started = Instant::now();

        let outcome = match step_cfg.kind {
            StepKind::Shell => run_shell_step(
                ctx,
                project,
                spec,
                step_cfg,
                run,
                index,
                workdir,
                ci_dir.as_deref(),
                effective_timeout,
            ),
            StepKind::Act => run_act_step(
                ctx,
                project,
                spec,
                step_cfg,
                run,
                index,
                workdir,
                ci_dir,
                repo,
                effective_timeout,
            ),
        };

        let duration_ms = started.elapsed().as_millis() as u64;
        let (status, code) = match &outcome {
            Ok((Outcome::Success, _)) => (StepStatus::Success, Some(0)),
            Ok((Outcome::Failed(c), _)) => (StepStatus::Failure, Some(*c)),
            Ok((Outcome::Timeout, _)) => (StepStatus::Timeout, None),
            Ok((Outcome::Cancelled, _)) => (StepStatus::Cancelled, None),
            Ok((Outcome::Spawn, _)) => (StepStatus::Failure, None),
            Err(e) => {
                log::error!(
                    "[{}] {} {}: {e:#}",
                    project.name,
                    phase.as_str(),
                    step_cfg.name
                );
                (StepStatus::Failure, None)
            }
        };
        if let Ok((_, substeps)) = outcome {
            if let Some(step) = run.steps.get_mut(index) {
                step.substeps = substeps;
            }
        }
        set_step(run, index, status, Some(duration_ms), code);
        if status == StepStatus::Cancelled {
            run.status = RunStatus::Cancelled;
        }
        log::info!(
            "[{}] {} {}: {} ({}ms)",
            project.name,
            phase.as_str(),
            step_cfg.name,
            status.label(),
            duration_ms
        );
        notify(run, i);

        if !status.is_ok() {
            ok = false;
            if status != StepStatus::Cancelled {
                run.failed_step = Some(step_cfg.name.clone());
            }
            for later in &steps[i + 1..] {
                if let Some(pos) = step_index(run, phase, &later.name) {
                    set_step(run, pos, StepStatus::Skipped, None, None);
                }
            }
            break;
        }
    }
    sync_checks(run);
    ok
}

fn set_step(
    run: &mut Run,
    index: usize,
    status: StepStatus,
    duration: Option<u64>,
    code: Option<i32>,
) {
    if let Some(step) = run.steps.get_mut(index) {
        step.status = status;
        step.duration_ms = duration;
        step.exit_code = code;
    }
}

#[allow(clippy::too_many_arguments)]
fn publish(
    ctx: &Ctx<'_>,
    project: &ProjectCfg,
    run: &Run,
    check: &Option<CheckHandle>,
    throttle: &Throttle,
    phase: Phase,
    index: usize,
    repo: Option<&str>,
) {
    (ctx.on_update)(run);
    persist(ctx, run);
    if !ctx.cfg.github_enabled_for(project) {
        return;
    }
    let (Some(gh), Some(repo), Some(check)) = (ctx.github, repo, check.as_ref()) else {
        return;
    };
    // Every step transition forces an update; otherwise the throttle keeps it
    // to roughly one per 10 seconds.
    if !throttle.allows(true) {
        return;
    }
    let steps = match phase {
        Phase::Ci => &project.ci,
        Phase::Deploy => &project.deploy,
    };
    let total = steps.len();
    let name = &steps[index].name;
    let label = match phase {
        Phase::Ci => "CI",
        Phase::Deploy => "Deploy",
    };
    let title = format!("{label}: step {}/{total} {name}", index + 1);
    let reporter = reporter_for(ctx, project, run, phase, repo);
    if let Err(e) = gh.progress(&reporter, check, run, title) {
        log::warn!("[{}] github progress update failed: {e:#}", project.name);
    }
}

fn reporter_for(
    ctx: &Ctx<'_>,
    project: &ProjectCfg,
    run: &Run,
    phase: Phase,
    repo: &str,
) -> PhaseReporter {
    PhaseReporter {
        repo: repo.to_string(),
        sha: run.sha.clone(),
        context: match phase {
            Phase::Ci => project.contexts.ci.clone(),
            Phase::Deploy => project.contexts.deploy.clone(),
        },
        phase,
        run_id: run.id.clone(),
        details_url: ctx
            .cfg
            .server
            .as_ref()
            .and_then(|s| s.public_url.as_ref())
            .map(|base| format!("{}/#/runs/{}", base.trim_end_matches('/'), run.id)),
        state_dir: ctx.state_dir.to_path_buf(),
    }
}

fn start_report(
    ctx: &Ctx<'_>,
    project: &ProjectCfg,
    run: &Run,
    repo: Option<&str>,
    phase: Phase,
) -> Option<CheckHandle> {
    if !ctx.cfg.github_enabled_for(project) {
        return None;
    }
    let gh = ctx.github?;
    let repo = repo.or(project.github_repo.as_deref())?;
    if project.deploy.is_empty() && phase == Phase::Deploy {
        return None;
    }
    let reporter = reporter_for(ctx, project, run, phase, repo);
    match gh.start_phase(&reporter) {
        Ok(handle) => handle,
        Err(e) => {
            log::warn!(
                "[{}] github {} start failed: {e:#}",
                project.name,
                phase.as_str()
            );
            None
        }
    }
}

fn finish_report(
    ctx: &Ctx<'_>,
    project: &ProjectCfg,
    run: &Run,
    check: &Option<CheckHandle>,
    phase: Phase,
    repo: Option<&str>,
) {
    if !ctx.cfg.github_enabled_for(project) {
        return;
    }
    let (Some(gh), Some(check), Some(repo)) = (ctx.github, check.as_ref(), repo) else {
        return;
    };
    let reporter = reporter_for(ctx, project, run, phase, repo);
    if let Err(e) = gh.finish_phase(&reporter, check, run) {
        log::warn!(
            "[{}] github {} finish failed: {e:#}",
            project.name,
            phase.as_str()
        );
    }
}

fn cache_enabled(ctx: &Ctx<'_>, project: &ProjectCfg) -> bool {
    project.cache.unwrap_or_else(|| ctx.cfg.act().cache)
}

fn base_env(
    ctx: &Ctx<'_>,
    run: &Run,
    project: &ProjectCfg,
    spec: &RunSpec,
    workdir: &Path,
    ci_dir: Option<&Path>,
) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    env.insert("LUNACY_SHA".into(), run.sha.clone());
    env.insert("LUNACY_BRANCH".into(), project.branch.clone());
    env.insert("LUNACY_REF".into(), spec.git_ref.clone());
    env.insert("LUNACY_PROJECT".into(), project.name.clone());
    env.insert(
        "LUNACY_WORKDIR".into(),
        workdir.to_string_lossy().to_string(),
    );
    env.insert("LUNACY_RUN_ID".into(), run.id.clone());
    if let Some(pr) = &spec.pr {
        env.insert("LUNACY_PR_NUMBER".into(), pr.number.to_string());
    }
    // The act clone, so a deploy step can pick up what the CI job built in it.
    if let Some(dir) = ci_dir {
        env.insert("LUNACY_CI_DIR".into(), dir.to_string_lossy().to_string());
        if spec.action.is_some() {
            env.insert(
                "LUNACY_ARTIFACT_DIR".into(),
                dir.to_string_lossy().to_string(),
            );
        }
    }
    if cache_enabled(ctx, project) {
        let cache_root = ctx.cfg.act().effective_cache_dir(ctx.state_dir);
        let slug = crate::config::project_cache_slug(&project.name);
        let dir_name = if ctx.project_run_slot == 0 {
            slug
        } else {
            format!("{slug}-slot-{}", ctx.project_run_slot)
        };
        let project_cache = cache_root.join("projects").join(dir_name);
        let _ = fs::create_dir_all(&project_cache);
        env.insert(
            "LUNACY_CACHE_DIR".into(),
            project_cache.to_string_lossy().to_string(),
        );
        env.insert("DOCKER_BUILDKIT".into(), "1".into());
        env.insert("COMPOSE_DOCKER_CLI_BUILD".into(), "1".into());
    }
    env
}

#[allow(clippy::too_many_arguments)]
fn run_shell_step(
    ctx: &Ctx<'_>,
    project: &ProjectCfg,
    spec: &RunSpec,
    step: &StepCfg,
    run: &Run,
    index: usize,
    workdir: &Path,
    ci_dir: Option<&Path>,
    effective_timeout: Duration,
) -> Result<(Outcome, Vec<Substep>)> {
    let shell = crate::config::resolve_shell(&ctx.cfg.general, Some(project), Some(step), ctx.os);
    let (program, args) = shell.split_first().context("empty shell argv")?;
    let mut argv: Vec<String> = args.to_vec();
    argv.push(step.run.clone().unwrap_or_default());

    let mut env = base_env(ctx, run, project, spec, workdir, ci_dir);
    env.extend(project.env.clone());
    env.extend(step.env.clone());

    let cwd = match &step.cwd {
        Some(c) if c.is_absolute() => c.clone(),
        Some(c) => workdir.join(c),
        None => workdir.to_path_buf(),
    };

    let exec_spec = ExecSpec {
        program: program.clone(),
        args: argv,
        cwd,
        env,
        timeout: effective_timeout,
        log_path: run_log_path(ctx.state_dir, &project.name, &run.id, index),
    };
    let log_hook: Option<LineSink> = ctx.on_log_chunk.as_ref().map(|cb| {
        let cb = cb.clone();
        Arc::new(move |chunk: &str| cb(index, chunk)) as LineSink
    });
    Ok((
        exec::exec_with_log_hook(&exec_spec, None, log_hook, ctx.cancel)?.outcome,
        Vec::new(),
    ))
}

#[allow(clippy::too_many_arguments)]
fn run_act_step(
    ctx: &Ctx<'_>,
    project: &ProjectCfg,
    spec: &RunSpec,
    step: &StepCfg,
    run: &Run,
    index: usize,
    workdir: &Path,
    ci_dir: &mut Option<PathBuf>,
    repo: Option<&str>,
    effective_timeout: Duration,
) -> Result<(Outcome, Vec<Substep>)> {
    let act_cfg = ctx.cfg.act();
    let platform_map =
        act::resolve_platforms(ctx.os, &act_cfg, &project.platforms, &step.platforms);
    let workflow = step.workflow.clone().unwrap_or_default();
    let step_deadline = Instant::now() + effective_timeout;

    // act copies the working tree and needs a usable `.git`, so no git worktree.
    // One clone per run, kept under the state dir so the CI job's `build/`
    // output survives for a later deploy step (`LUNACY_CI_DIR`).
    let clone_path = match ci_dir.clone() {
        Some(path) => path,
        None => {
            let path = ctx.state_dir.join("checkouts").join(&run.id).join("repo");
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("creating {}", parent.display()))?;
            }
            git::clone_at(workdir, &path, "origin", &run.sha)
                .with_context(|| format!("cloning {} for act", workdir.display()))?;
            *ci_dir = Some(path.clone());
            path
        }
    };

    let log_path = run_log_path(ctx.state_dir, &project.name, &run.id, index);
    if let Some(parent) = log_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let human_log = Arc::new(Mutex::new(fs::File::create(&log_path)?));
    let emit_human_line = |line: &str| {
        let mut chunk = String::with_capacity(line.len() + 1);
        chunk.push_str(line);
        chunk.push('\n');
        if let Ok(mut f) = human_log.lock() {
            let _ = f.write_all(chunk.as_bytes());
            let _ = f.flush();
            if let Some(cb) = &ctx.on_log_chunk {
                cb(index, &chunk);
            }
        }
    };

    if is_cancelled(ctx) {
        emit_human_line("[lunacy] cancelled before starting act");
        return Ok((Outcome::Cancelled, Vec::new()));
    }

    let workflow_text = fs::read_to_string(clone_path.join(&workflow)).ok();
    let runs_on = act::job_runs_on(workflow_text.as_deref(), step.job.as_deref());
    let self_hosted = act::uses_self_hosted(&platform_map, &runs_on);
    let argv = act::act_command(&act_cfg, self_hosted);
    let wsl = !self_hosted && act_cfg.is_wsl();

    let tmp = TempDir::new().context("creating act temp files")?;
    let event_file = tmp.path().join("event.json");
    let (event_name, event_body) = match &spec.pr {
        Some(pr) => {
            let base_sha = if pr.base_sha.is_empty() && !pr.base_ref.is_empty() {
                let base_branch = pr
                    .base_ref
                    .strip_prefix("refs/heads/")
                    .unwrap_or(&pr.base_ref);
                git::rev_parse(workdir, &format!("{}/{}", project.remote, base_branch))
                    .unwrap_or_default()
            } else {
                pr.base_sha.clone()
            };
            (
                "pull_request".to_string(),
                act::pull_request_event_json(
                    pr.number,
                    &pr.title,
                    &run.sha,
                    &pr.head_ref,
                    &base_sha,
                    &pr.base_ref,
                    &project.branch,
                    repo.or(project.github_repo.as_deref()),
                ),
            )
        }
        None => (
            step.event().to_string(),
            push_event(ctx, project, workdir, &run.sha, &spec.git_ref, repo),
        ),
    };
    fs::write(&event_file, event_body)?;

    let secret_file = if step.secrets.is_empty() {
        None
    } else {
        let path = tmp.path().join("secrets");
        write_kv_file(&path, &step.secrets)?;
        Some(path)
    };
    let artifact_dir = ctx
        .state_dir
        .join("artifacts")
        .join(&run.id)
        .join(format!("step{index}"));
    fs::create_dir_all(&artifact_dir)?;

    let act_max_concurrent = ctx.cfg.effective_act_max_concurrent();
    // Acquire an `act` flock slot before building per-slot cache/port arguments.
    let act_lock = match ActLock::acquire_slot(
        ctx.act_lock,
        act_max_concurrent,
        ctx.cancel,
        Some(step_deadline),
    )? {
        LockOutcome::Acquired(lock) => lock,
        LockOutcome::Cancelled => {
            emit_human_line("[lunacy] cancelled while waiting for act lock");
            return Ok((Outcome::Cancelled, Vec::new()));
        }
        LockOutcome::TimedOut => {
            emit_human_line(&format!(
                "[lunacy] timed out after {}s while waiting for act lock",
                effective_timeout.as_secs()
            ));
            return Ok((Outcome::Timeout, Vec::new()));
        }
    };

    let remaining = step_deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        emit_human_line(&format!(
            "[lunacy] timed out after {}s",
            effective_timeout.as_secs()
        ));
        return Ok((Outcome::Timeout, Vec::new()));
    }

    // Free ports are picked while holding the act slot, right before act starts, so a
    // service container from this run never races another run for a fixed host port.
    let vars = resolve_auto_ports(&step.vars, act::allocate_ephemeral_port);
    for (k, v) in &vars {
        if step.vars.get(k).is_some_and(|raw| raw == AUTO_PORT) {
            emit_human_line(&format!("[lunacy] {k}={v} (auto-port)"));
        }
    }
    let var_file = if vars.is_empty() {
        None
    } else {
        let path = tmp.path().join("vars");
        write_kv_file(&path, &vars)?;
        Some(path)
    };

    let cache_plan = if cache_enabled(ctx, project) {
        let cache_root = act_cfg.effective_cache_dir(ctx.state_dir);
        let action_cache_path = act::act_action_cache_dir(&cache_root, act_lock.slot);
        let cache_server_path = act::act_cache_server_dir(&cache_root, act_lock.slot);
        fs::create_dir_all(&action_cache_path)?;
        fs::create_dir_all(&cache_server_path)?;

        let mut combined_user_args = act_cfg.args.clone();
        combined_user_args.extend(project.act_args.iter().cloned());
        combined_user_args.extend(step.args.iter().cloned());
        let pull_false = !self_hosted
            && !act::has_pull_flag(&combined_user_args)
            && all_platform_images_present_locally(&platform_map, wsl);

        Some(ActCachePlan {
            action_cache_path,
            cache_server_path,
            project_slug: crate::config::project_cache_slug(&project.name),
            project_run_slot: ctx.project_run_slot,
            pull_false,
            include_container_volumes: !self_hosted,
            project_env: project.env.clone(),
        })
    } else {
        None
    };

    let artifact_server_port = if act_max_concurrent > 1 {
        act::allocate_ephemeral_port()
    } else {
        None
    };

    let plan = ActPlan {
        event_file,
        secret_file,
        var_file,
        artifact_dir,
        artifact_server_port,
        workflow,
        job: step.job.clone(),
        event: event_name,
        project_args: project.act_args.clone(),
        cache: cache_plan,
        run_id: (!self_hosted).then(|| run.id.clone()),
    };
    let args = act::build_args(&plan, step, &platform_map, &act_cfg, wsl);

    let (program, prefix) = argv.split_first().context("empty act command")?;
    let mut full_args: Vec<String> = prefix.to_vec();
    full_args.extend(args);
    if wsl {
        // act runs inside WSL, so the paths it receives must be WSL paths too.
        full_args = act::wsl_translate_args(&full_args);
    }

    let mut env = base_env(ctx, run, project, spec, workdir, Some(&clone_path));
    env.extend(project.env.clone());
    env.extend(step.env.clone());

    let progress = Arc::new(Mutex::new(ActProgress::new()));

    // act writes JSON events; the per-step log keeps their `msg` text instead.
    let sink: LineSink = {
        let progress = progress.clone();
        let human_log = human_log.clone();
        let on_log_chunk = ctx.on_log_chunk.clone();
        Arc::new(move |line: &str| {
            let text = {
                let Ok(mut p) = progress.lock() else { return };
                match p.feed(line) {
                    Some(msg) => p.human_line(msg.trim_end()),
                    None => line.to_string(),
                }
            };
            if text.is_empty() {
                return;
            }
            let mut chunk = String::with_capacity(text.len() + 1);
            chunk.push_str(&text);
            chunk.push('\n');
            if let Ok(mut f) = human_log.lock() {
                let _ = f.write_all(chunk.as_bytes());
                let _ = f.flush();
                if let Some(cb) = &on_log_chunk {
                    cb(index, &chunk);
                }
            }
        })
    };

    let containers_before = list_act_containers(wsl);

    let spec = ExecSpec {
        program: program.clone(),
        args: full_args,
        // WSL mode mounts Windows drives under /mnt, so the clone is reached
        // through its translated path.
        cwd: if wsl {
            act::wsl_path(&clone_path)
        } else {
            clone_path.clone()
        },
        env,
        timeout: remaining,
        // Raw act output is throwaway; the human log above is the real one.
        log_path: tmp.path().join("act-raw.log"),
    };
    let result = exec::exec(&spec, Some(sink), ctx.cancel)?;

    if matches!(result.outcome, Outcome::Cancelled | Outcome::Timeout) {
        cleanup_new_act_containers(wsl, &containers_before, Some(run.id.as_str()));
        if let Ok(mut p) = progress.lock() {
            let final_status = match result.outcome {
                Outcome::Cancelled => StepStatus::Cancelled,
                Outcome::Timeout => StepStatus::Timeout,
                _ => unreachable!(),
            };
            p.finalize_running(final_status);
        }
    }

    drop(act_lock);
    let substeps = progress.lock().map(|p| p.substeps()).unwrap_or_default();
    Ok((result.outcome, substeps))
}

fn docker_command(wsl: bool) -> std::process::Command {
    if wsl {
        let mut cmd = std::process::Command::new("wsl.exe");
        cmd.args(["-e", "docker"]);
        cmd
    } else {
        std::process::Command::new("docker")
    }
}

/// Run a short-lived best-effort `docker` command with a bounded timeout, returning stdout on exit 0.
fn run_docker_stdout(mut cmd: std::process::Command, timeout: Duration) -> Option<String> {
    use std::io::Read;
    let mut child = cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take();
    let reader = std::thread::spawn(move || {
        let mut buf = String::new();
        if let Some(mut out) = stdout {
            let _ = out.read_to_string(&mut buf);
        }
        buf
    });
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let text = reader.join().unwrap_or_default();
                return status.success().then_some(text);
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader.join();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return None;
            }
        }
    }
}

/// True when `platforms` has at least one container image mapping and every mapped
/// container image already exists locally (`docker image inspect <img_ref>` succeeds).
fn all_platform_images_present_locally(platforms: &BTreeMap<String, String>, wsl: bool) -> bool {
    let images: BTreeSet<&str> = platforms
        .values()
        .map(String::as_str)
        .filter(|v| !v.is_empty() && *v != act::SELF_HOSTED)
        .collect();
    if images.is_empty() {
        return false;
    }
    images.into_iter().all(|img| {
        let mut cmd = docker_command(wsl);
        cmd.args(["image", "inspect", img]);
        run_docker_stdout(cmd, Duration::from_secs(3)).is_some()
    })
}

fn list_act_containers(wsl: bool) -> Option<BTreeSet<String>> {
    let mut cmd = docker_command(wsl);
    cmd.args(["ps", "-aq", "--filter", "name=^/?act-"]);
    let stdout = run_docker_stdout(cmd, Duration::from_secs(3))?;
    Some(
        stdout
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(String::from)
            .collect(),
    )
}

fn list_labeled_run_containers(wsl: bool, run_id: &str) -> BTreeSet<String> {
    if run_id.is_empty() {
        return BTreeSet::new();
    }
    let mut cmd = docker_command(wsl);
    cmd.args([
        "ps",
        "-aq",
        "--filter",
        &format!(
            "label={}={}",
            act::CONTAINER_RUN_ID_LABEL,
            act::run_id_label_value(run_id)
        ),
    ]);
    let Some(stdout) = run_docker_stdout(cmd, Duration::from_secs(3)) else {
        return BTreeSet::new();
    };
    stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(String::from)
        .collect()
}

/// True when `docker inspect` output matches `run_id` via the `lunacy.run_id` label
/// or via a checkout/artifact mount or working directory path containing `run_id`.
fn container_inspect_matches_run(inspect_output: &str, run_id: &str) -> bool {
    if run_id.is_empty() {
        return false;
    }
    let label = act::run_id_label_value(run_id);
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(inspect_output) {
        let items: &[serde_json::Value] = match val.as_array() {
            Some(arr) => arr.as_slice(),
            None => std::slice::from_ref(&val),
        };
        for item in items {
            if item
                .pointer(&format!("/Config/Labels/{}", act::CONTAINER_RUN_ID_LABEL))
                .and_then(|v| v.as_str())
                == Some(label.as_str())
            {
                return true;
            }
            if let Some(mounts) = item.get("Mounts").and_then(|v| v.as_array()) {
                for m in mounts {
                    if m.get("Source")
                        .and_then(|v| v.as_str())
                        .is_some_and(|s| s.contains(run_id))
                    {
                        return true;
                    }
                }
            }
            if item
                .pointer("/Config/WorkingDir")
                .and_then(|v| v.as_str())
                .is_some_and(|s| s.contains(run_id))
            {
                return true;
            }
        }
        return false;
    }
    inspect_output.contains(&format!("{}={label}", act::CONTAINER_RUN_ID_LABEL))
        || inspect_output.contains(run_id)
}

fn cleanup_new_act_containers(
    wsl: bool,
    before: &Option<BTreeSet<String>>,
    run_id_filter: Option<&str>,
) {
    let Some(before) = before else { return };
    let mut to_remove: BTreeSet<String> = BTreeSet::new();
    if let Some(run_id) = run_id_filter {
        // Direct label lookup catches both job and service containers tagged with `lunacy.run_id`.
        to_remove.extend(list_labeled_run_containers(wsl, run_id));
    }
    if let Some(after) = list_act_containers(wsl) {
        let mut new_ids: Vec<String> = after.difference(before).cloned().collect();
        if let Some(run_id) = run_id_filter {
            // Parallel act runs share the Docker daemon; only remove containers whose
            // inspect output matches this run's `lunacy.run_id` label or unique checkout path.
            new_ids.retain(|id| {
                if to_remove.contains(id) {
                    return false;
                }
                let mut cmd = docker_command(wsl);
                cmd.args(["inspect", id]);
                run_docker_stdout(cmd, Duration::from_secs(3))
                    .is_some_and(|out| container_inspect_matches_run(&out, run_id))
            });
        }
        to_remove.extend(new_ids);
    }
    if to_remove.is_empty() {
        return;
    }
    let new_ids: Vec<String> = to_remove.into_iter().collect();
    log::info!(
        "cleaning up {} leftover act container(s): {:?}",
        new_ids.len(),
        new_ids
    );
    let mut cmd = docker_command(wsl);
    cmd.args(["rm", "-f"]);
    for id in &new_ids {
        cmd.arg(id);
    }
    let _ = run_docker_stdout(cmd, Duration::from_secs(5));
}

/// Remove the run's act clone. Files act created with `--bind` can be root-owned,
/// so a failure only warns: the run already happened and must not be failed by it.
fn cleanup_ci_dir(state_dir: &Path, run_id: &str) {
    let dir = state_dir.join("checkouts").join(run_id);
    if !dir.exists() {
        return;
    }
    if let Err(e) = fs::remove_dir_all(&dir) {
        log::warn!(
            "could not remove the act clone {} ({e}); remove it with `sudo rm -rf {}`",
            dir.display(),
            dir.display()
        );
    }
}

/// The push event for `sha`: a realistic `before` so workflows that read
/// `before..after` see only this commit, plus the message and pusher.
fn push_event(
    ctx: &Ctx<'_>,
    project: &ProjectCfg,
    repo_dir: &Path,
    sha: &str,
    git_ref: &str,
    repo: Option<&str>,
) -> String {
    let last = crate::model::read_last_sha(ctx.state_dir, &project.name);
    let last_is_ancestor = last
        .as_deref()
        .map(|l| l != sha && git::is_ancestor(repo_dir, l, sha).unwrap_or(false))
        .unwrap_or(false);
    let first_parent = git::rev_parse(repo_dir, &format!("{sha}^")).ok();
    let before = act::pick_before(last.as_deref(), last_is_ancestor, first_parent.as_deref());
    let (message, name, email) = git::commit_details(repo_dir, sha);
    let target_ref = if git_ref.is_empty() {
        project.branch.as_str()
    } else {
        git_ref
    };
    act::event_json(
        sha,
        &before,
        target_ref,
        repo.or(project.github_repo.as_deref()),
        &message,
        (&name, &email),
    )
}

/// A step var with this value gets a free 127.0.0.1 port, chosen per act run.
pub const AUTO_PORT: &str = "auto-port";

/// Replace every `auto-port` var with a distinct free port from `pick`. A var the picker
/// cannot fill keeps `auto-port`, so the workflow fails loudly instead of binding port 0.
fn resolve_auto_ports(
    vars: &BTreeMap<String, String>,
    mut pick: impl FnMut() -> Option<u16>,
) -> BTreeMap<String, String> {
    let mut taken = std::collections::BTreeSet::new();
    vars.iter()
        .map(|(k, v)| {
            if v != AUTO_PORT {
                return (k.clone(), v.clone());
            }
            // The OS may hand back a port it just gave out; never use one twice in a run.
            let port = (0..16).filter_map(|_| pick()).find(|p| taken.insert(*p));
            (k.clone(), port.map_or_else(|| v.clone(), |p| p.to_string()))
        })
        .collect()
}

fn write_kv_file(path: &Path, map: &BTreeMap<String, String>) -> Result<()> {
    let mut text = String::new();
    for (k, v) in map {
        text.push_str(&format!("{k}={v}\n"));
    }
    fs::write(path, text)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// Compute the lock file path for a slot in the `act` flock pool.
///
/// Slot `0` uses `base_path` directly (compatible with external `flock` tools);
/// slot `i > 0` uses `<base_path>.{i}` (e.g. `act.lock.1`, `act.lock.2`).
pub fn act_lock_slot_path(base_path: &Path, slot: usize) -> PathBuf {
    if slot == 0 {
        base_path.to_path_buf()
    } else {
        let mut os = base_path.as_os_str().to_os_string();
        os.push(format!(".{slot}"));
        PathBuf::from(os)
    }
}

/// Held exclusive `flock(2)` slot in the machine-wide `act` lock pool.
pub struct ActLock {
    file: fs::File,
    pub slot: usize,
}

/// Result of attempting to acquire an [`ActLock`] slot.
pub enum LockOutcome {
    Acquired(ActLock),
    Cancelled,
    TimedOut,
}

impl ActLock {
    /// Acquire one exclusive `flock(2)` slot from `0..max_slots`, probing non-blockingly
    /// and sleeping up to 150 ms between rounds while checking `cancel` and `deadline`.
    pub fn acquire_slot(
        base_path: &Path,
        max_slots: usize,
        cancel: Option<&AtomicBool>,
        deadline: Option<Instant>,
    ) -> Result<LockOutcome> {
        use fs2::FileExt;
        let slots = max_slots.max(1);
        if let Some(parent) = base_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let contended_os = fs2::lock_contended_error().raw_os_error();
        loop {
            if cancel.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
                return Ok(LockOutcome::Cancelled);
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Ok(LockOutcome::TimedOut);
            }
            for slot in 0..slots {
                let path = act_lock_slot_path(base_path, slot);
                let file = fs::OpenOptions::new()
                    .create(true)
                    .truncate(false)
                    .write(true)
                    .open(&path)
                    .with_context(|| format!("opening act lock {}", path.display()))?;
                match file.try_lock_exclusive() {
                    Ok(()) => return Ok(LockOutcome::Acquired(ActLock { file, slot })),
                    Err(e)
                        if e.kind() == std::io::ErrorKind::WouldBlock
                            || (contended_os.is_some() && e.raw_os_error() == contended_os) =>
                    {
                        continue;
                    }
                    Err(e) => {
                        return Err(e).with_context(|| format!("locking {}", path.display()));
                    }
                }
            }
            let sleep_for = match deadline {
                Some(d) => d
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(150)),
                None => Duration::from_millis(150),
            };
            if sleep_for.is_zero() {
                return Ok(LockOutcome::TimedOut);
            }
            std::thread::sleep(sleep_for);
        }
    }
}

impl Drop for ActLock {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.file);
    }
}

fn persist(ctx: &Ctx<'_>, run: &Run) {
    if let Err(e) = persist_run(ctx.state_dir, run) {
        log::warn!("persisting run {}: {e}", run.id);
    }
}

fn finish(
    ctx: &Ctx<'_>,
    run: &mut Run,
    repo: Option<&str>,
    discord: Option<&(Arc<Discord>, bool)>,
) {
    run.finished_at = Some(now_secs());
    if run.status == RunStatus::Running {
        let any_failed = run
            .steps
            .iter()
            .any(|s| matches!(s.status, StepStatus::Failure | StepStatus::Timeout));
        run.status = if any_failed {
            RunStatus::Failure
        } else {
            RunStatus::Success
        };
    }
    if run.status == RunStatus::Success {
        run.failed_step = None;
    }
    persist(ctx, run);
    (ctx.on_update)(run);
    if let Some((d, _)) = discord {
        if let Err(e) = d.notify_finish(run, repo, ctx.state_dir) {
            log::warn!("discord finish notification failed: {e:#}");
        }
    }
    log::info!(
        "[{}] {} {} in {}s",
        run.project,
        short_sha(&run.sha),
        match run.status {
            RunStatus::Success => "succeeded",
            RunStatus::Failure => "failed",
            RunStatus::Error => "errored",
            RunStatus::Cancelled => "cancelled",
            RunStatus::Running | RunStatus::Queued | RunStatus::InProgress => "still running",
        },
        run.duration_secs()
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_port_vars_get_distinct_free_ports() {
        let vars: BTreeMap<String, String> =
            [("PG", AUTO_PORT), ("REDIS", AUTO_PORT), ("FIXED", "9000")]
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
        // The picker repeats 40001 to prove one run never reuses a port.
        let mut ports = [40001, 40001, 40002].into_iter();
        let out = resolve_auto_ports(&vars, || ports.next());
        assert_eq!(out["PG"], "40001");
        assert_eq!(out["REDIS"], "40002");
        assert_eq!(out["FIXED"], "9000");

        // No port available: the value stays visible instead of becoming port 0.
        let none = resolve_auto_ports(&vars, || None);
        assert_eq!(none["PG"], AUTO_PORT);

        // Real picker: two real, different ports.
        let real = resolve_auto_ports(&vars, act::allocate_ephemeral_port);
        assert_ne!(real["PG"], real["REDIS"]);
        assert!(real["PG"].parse::<u16>().is_ok_and(|p| p > 0));
    }

    #[test]
    fn act_lock_slot_paths_and_concurrent_pool() {
        let dir = tempfile::tempdir().expect("tempdir");
        let base = dir.path().join("act.lock");
        assert_eq!(act_lock_slot_path(&base, 0), base);
        assert_eq!(act_lock_slot_path(&base, 1), dir.path().join("act.lock.1"));
        assert_eq!(act_lock_slot_path(&base, 2), dir.path().join("act.lock.2"));

        // Acquire 2 slots concurrently when max_slots = 2.
        let lock0 = match ActLock::acquire_slot(&base, 2, None, None).unwrap() {
            LockOutcome::Acquired(l) => l,
            _ => panic!("expected slot 0"),
        };
        assert_eq!(lock0.slot, 0);
        assert!(base.is_file(), "slot 0 must use exact base_path");

        let lock1 = match ActLock::acquire_slot(&base, 2, None, None).unwrap() {
            LockOutcome::Acquired(l) => l,
            _ => panic!("expected slot 1"),
        };
        assert_eq!(lock1.slot, 1);
        assert!(dir.path().join("act.lock.1").is_file());

        // 3rd acquisition must block/time out while both slots are held.
        let blocked = ActLock::acquire_slot(
            &base,
            2,
            None,
            Some(Instant::now() + Duration::from_millis(200)),
        )
        .unwrap();
        assert!(matches!(blocked, LockOutcome::TimedOut));

        // Releasing slot 0 allows a 3rd waiter to acquire slot 0 immediately.
        let base_clone = base.clone();
        let waiter = std::thread::spawn(move || {
            ActLock::acquire_slot(
                &base_clone,
                2,
                None,
                Some(Instant::now() + Duration::from_secs(5)),
            )
            .unwrap()
        });
        std::thread::sleep(Duration::from_millis(80));
        drop(lock0);
        let lock_next = match waiter.join().unwrap() {
            LockOutcome::Acquired(l) => l,
            _ => panic!("expected waiter to acquire released slot"),
        };
        assert_eq!(lock_next.slot, 0);

        // Cancellation interrupts waiting acquisition cleanly.
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_clone = cancel.clone();
        let base_clone2 = base.clone();
        let cancelled_waiter = std::thread::spawn(move || {
            ActLock::acquire_slot(
                &base_clone2,
                2,
                Some(cancel_clone.as_ref()),
                Some(Instant::now() + Duration::from_secs(5)),
            )
            .unwrap()
        });
        std::thread::sleep(Duration::from_millis(80));
        cancel.store(true, Ordering::SeqCst);
        assert!(matches!(
            cancelled_waiter.join().unwrap(),
            LockOutcome::Cancelled
        ));

        drop(lock_next);
        drop(lock1);
    }

    #[test]
    fn worktree_leaf_name_is_run_unique_and_sanitized() {
        assert_eq!(
            worktree_leaf_name("demo-1700000000-abcdef1"),
            "tree-demo-1700000000-abcdef1"
        );
        assert_eq!(worktree_leaf_name("a/b:c d"), "tree-a_b_c_d");
        assert_eq!(worktree_leaf_name(""), "tree");
    }

    #[test]
    fn container_inspect_matches_label_or_checkout_path_and_rejects_sibling_run() {
        let run_a = "demo-1000-aaaaaaa";
        let run_b = "demo-1000-bbbbbbb";

        // Matches via lunacy.run_id Docker label (e.g. service container without repo bind mount).
        let by_label = serde_json::json!([{
            "Config": {
                "Labels": { "lunacy.run_id": run_a },
                "WorkingDir": "/app"
            },
            "Mounts": []
        }])
        .to_string();
        assert!(container_inspect_matches_run(&by_label, run_a));
        assert!(!container_inspect_matches_run(&by_label, run_b));

        // Matches via bind mount checkout path containing run_id.
        let by_mount = serde_json::json!([{
            "Config": { "Labels": {}, "WorkingDir": "/workspace" },
            "Mounts": [{ "Source": format!("/var/lib/lunacy/checkouts/{run_a}/repo") }]
        }])
        .to_string();
        assert!(container_inspect_matches_run(&by_mount, run_a));
        assert!(!container_inspect_matches_run(&by_mount, run_b));

        // Unrelated sibling run container must NOT match.
        let sibling = serde_json::json!([{
            "Config": {
                "Labels": { "lunacy.run_id": run_b },
                "WorkingDir": "/workspace"
            },
            "Mounts": [{ "Source": format!("/var/lib/lunacy/checkouts/{run_b}/repo") }]
        }])
        .to_string();
        assert!(!container_inspect_matches_run(&sibling, run_a));
        assert!(!container_inspect_matches_run(&sibling, ""));
    }

    #[test]
    fn base_env_isolates_lunacy_cache_dir_per_project_run_slot() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state_dir = dir.path().join("state");
        let repo = dir.path().join("repo");
        let act_lock = state_dir.join("act.lock");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&repo).unwrap();

        let mut cfg = Config::default();
        cfg.general.state_dir = Some(state_dir.clone());
        let project = ProjectCfg {
            public: false,
            public_logs: false,
            public_commits: false,
            name: "My App".into(),
            repo_path: repo.clone(),
            remote: "origin".into(),
            branch: "master".into(),
            enabled: None,
            github_repo: None,
            github_enabled: None,
            github_actions: None,
            checkout: Checkout::Worktree,
            poll_interval: None,
            trigger_mode: None,
            step_timeout: None,
            timeout: None,
            env: BTreeMap::new(),
            contexts: Default::default(),
            discord_enabled: None,
            discord_webhook_url: None,
            discord_webhook_url_file: None,
            notify_on_start: None,
            discord_notify_on: None,
            discord_username: None,
            discord_mention_on_failure: None,
            shell: None,
            platforms: BTreeMap::new(),
            act_args: Vec::new(),
            watch_prs: false,
            deploy_refs: Vec::new(),
            watch_tags: false,
            cache: Some(true),
            max_concurrent_runs: Some(2),
            ci: Vec::new(),
            deploy: Vec::new(),
        };
        let run = Run::new(
            &project.name,
            "1111111111111111111111111111111111111111",
            "test".into(),
            Trigger::Manual,
            Vec::new(),
        );
        let spec = RunSpec {
            sha: run.sha.clone(),
            trigger: Trigger::Manual,
            git_ref: "master".into(),
            pr: None,
            deploy_only: false,
            force_deploy: false,
            action: None,
            trigger_reason: None,
        };
        let noop = |_: &Run| {};

        let ctx0 = Ctx {
            cfg: &cfg,
            state_dir: &state_dir,
            os: Os::current(),
            github: None,
            on_update: &noop,
            act_lock: &act_lock,
            cancel: None,
            on_log_chunk: None,
            deploy_lock: None,
            repo_git_lock: None,
            project_run_slot: 0,
        };
        let env0 = base_env(&ctx0, &run, &project, &spec, &repo, None);
        let expected0 = cfg
            .act()
            .effective_cache_dir(&state_dir)
            .join("projects")
            .join("my-app");
        assert_eq!(
            env0.get("LUNACY_CACHE_DIR").map(String::as_str),
            Some(expected0.to_string_lossy().as_ref())
        );

        let ctx1 = Ctx {
            project_run_slot: 1,
            ..ctx0
        };
        let env1 = base_env(&ctx1, &run, &project, &spec, &repo, None);
        let expected1 = cfg
            .act()
            .effective_cache_dir(&state_dir)
            .join("projects")
            .join("my-app-slot-1");
        assert_eq!(
            env1.get("LUNACY_CACHE_DIR").map(String::as_str),
            Some(expected1.to_string_lossy().as_ref())
        );
        assert!(expected1.is_dir());

        let legacy = base_env(&ctx1, &run, &project, &spec, &repo, Some(&repo));
        assert!(!legacy.contains_key("LUNACY_ARTIFACT_DIR"));
        let actions = RunSpec {
            action: Some(crate::report::ActionsRun {
                id: 1,
                workflow_id: 2,
                attempt: 1,
                created_at: 1,
                sha: run.sha.clone(),
                branch: project.branch.clone(),
            }),
            ..spec
        };
        let env = base_env(&ctx1, &run, &project, &actions, &repo, Some(&repo));
        assert_eq!(env["LUNACY_ARTIFACT_DIR"], env["LUNACY_CI_DIR"]);
    }
}
