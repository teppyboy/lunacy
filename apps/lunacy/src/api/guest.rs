use super::*;

fn enabled(shared: &Shared) -> bool {
    shared
        .config
        .server
        .as_ref()
        .is_some_and(|s| s.guest_mode && !s.token_value().is_empty())
}

pub(crate) fn guest_enabled(state: &ApiState) -> bool {
    enabled(&state.shared.lock().expect("shared"))
}

fn safe_name(name: &str) -> bool {
    is_valid_segment(name) && !name.contains(':') && !name.ends_with(['.', ' '])
}

pub(crate) fn guest_visible(state: &ApiState, name: &str) -> bool {
    let shared = state.shared.lock().expect("shared");
    enabled(&shared) && visible(&shared, name)
}

fn visible(shared: &Shared, name: &str) -> bool {
    safe_name(name) && shared.config.project(name).is_some_and(|p| p.public)
}

pub(crate) fn guest_logs_allowed(state: &ApiState, project: &str) -> bool {
    let shared = state.shared.lock().expect("shared");
    enabled(&shared)
        && visible(&shared, project)
        && shared
            .config
            .project(project)
            .is_some_and(|p| p.public_logs)
}

// Reject redirected directories, file symlinks and filesystem aliases, including for logs not created yet.
fn direct_path(root: &Path, path: &Path) -> bool {
    let Ok(mut expected) = root.canonicalize() else {
        return false;
    };
    let Ok(relative) = path.strip_prefix(root) else {
        return false;
    };
    for component in relative {
        expected.push(component);
        match expected.symlink_metadata() {
            Ok(meta)
                if !meta.is_symlink()
                    && expected
                        .canonicalize()
                        .is_ok_and(|actual| actual == expected) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return true,
            _ => return false,
        }
    }
    true
}

pub(crate) fn guest_log_path(state: &ApiState, run: &Run, index: usize) -> Option<PathBuf> {
    if !guest_logs_allowed(state, &run.project) || !safe_name(&run.id) || index >= run.steps.len() {
        return None;
    }
    let root = state.shared.lock().expect("shared").state_dir.clone();
    let path = model::run_log_path(&root, &run.project, &run.id, index);
    direct_path(&root, &path).then_some(path)
}

fn disk_run(root: &Path, project: &str, id: &str) -> Option<Run> {
    let path = model::run_json_path(root, project, id);
    if !safe_name(id) || !direct_path(root, &path) || !path.is_file() {
        return None;
    }
    model::find_run(root, project, id).filter(|r| r.project == project && r.id == id)
}

fn history(root: &Path, project: &str, limit: usize) -> Vec<Run> {
    let dir = model::project_runs_dir(root, project);
    if !direct_path(root, &dir) {
        return vec![];
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return vec![];
    };
    let mut ids: Vec<_> = entries
        .flatten()
        .filter_map(|e| {
            e.file_name()
                .to_str()?
                .strip_suffix(".json")
                .map(str::to_owned)
        })
        .collect();
    ids.sort_unstable();
    ids.into_iter()
        .rev()
        .filter_map(|id| disk_run(root, project, &id))
        .take(limit)
        .collect()
}

pub(crate) fn guest_run(state: &ApiState, id: &str) -> Option<Run> {
    if !safe_name(id) {
        return None;
    }
    let (root, projects) = {
        let shared = state.shared.lock().expect("shared");
        if !enabled(&shared) {
            return None;
        }
        for p in shared.projects.iter().filter(|p| visible(&shared, &p.name)) {
            if let Some(run) = p
                .active_runs
                .iter()
                .map(|a| &a.run)
                .chain(&p.current_run)
                .chain(&p.last_run)
                .find(|r| r.project == p.name && r.id == id)
            {
                return Some(run.clone());
            }
        }
        (
            shared.state_dir.clone(),
            shared
                .config
                .projects
                .iter()
                .filter(|p| p.public && safe_name(&p.name))
                .map(|p| p.name.clone())
                .collect::<Vec<_>>(),
        )
    };
    let run = projects.iter().find_map(|name| disk_run(&root, name, id))?;
    let shared = state.shared.lock().expect("shared");
    (enabled(&shared) && visible(&shared, &run.project)).then_some(run)
}

pub(crate) fn guest_commits_allowed(state: &ApiState, name: &str) -> bool {
    let shared = state.shared.lock().expect("shared");
    enabled(&shared)
        && shared
            .config
            .project(name)
            .is_some_and(|p| p.public && p.public_commits)
}

pub(crate) fn guest_run_json(state: &ApiState, run: &Run) -> Value {
    run_json(run, guest_commits_allowed(state, &run.project))
}

fn run_json(run: &Run, commits: bool) -> Value {
    let mut value = json!({"id":run.id,"project":run.project,"status":run.status,"started_at":run.started_at,"finished_at":run.finished_at,
        "steps": run.steps.iter().enumerate().map(|(i,s)|json!({
            "name":format!("Step {}",i+1),"phase":s.phase,"status":s.status,"duration_ms":s.duration_ms
        })).collect::<Vec<_>>()});
    if commits {
        value["sha"] = json!(run.sha);
        value["subject"] = json!(run.subject.lines().next().unwrap_or_default());
        value["git_ref"] = json!(run.git_ref);
    }
    value
}

pub(crate) fn guest_projects(state: &ApiState) -> Value {
    let shared = state.shared.lock().expect("shared");
    if !enabled(&shared) {
        return json!([]);
    }
    Value::Array(shared.projects.iter().filter_map(|p| {
        let cfg = shared.config.project(&p.name).filter(|c|c.public && safe_name(&c.name))?;
        let project_run = |r:&Run| (r.project == p.name && safe_name(&r.id)).then(||run_json(r,cfg.public_commits));
        let current = p.current_run.as_ref().and_then(project_run);
        let active:Vec<_> = if p.active_runs.is_empty() && p.running {current.iter().cloned().collect()} else {p.active_runs.iter().filter_map(|a|project_run(&a.run)).collect()};
        let last = p.last_run.as_ref().and_then(project_run).or_else(||history(&shared.state_dir,&p.name,1).pop().as_ref().and_then(project_run));
        let mut value=json!({"name":p.name,"enabled":cfg.is_enabled(),"running":p.running,"public_logs":cfg.public_logs,
            "current_run":current,"active_runs":active,"last_run":last});
        if cfg.public_commits {value["branch"]=json!(p.branch); value["github_repo"]=json!(p.github_repo);}
        Some(value)
    }).collect())
}

pub(super) fn handle(
    state: &ApiState,
    method: Method,
    segments: &[&str],
    params: &BTreeMap<String, String>,
) -> Response {
    let missing = || error_response(404, "not found");
    if method != Method::GET {
        return error_response(403, "forbidden");
    }
    let result = match segments {
        ["api", "projects"] => Some(guest_projects(state)),
        ["api", "projects", name] => guest_projects(state)
            .as_array()
            .and_then(|a| a.iter().find(|p| p["name"] == *name).cloned()),
        ["api", "projects", name, "runs"] => {
            let root = {
                let shared = state.shared.lock().expect("shared");
                if !enabled(&shared) || !visible(&shared, name) {
                    return missing();
                }
                shared.state_dir.clone()
            };
            let limit = params
                .get("limit")
                .and_then(|s| s.parse().ok())
                .unwrap_or(20usize)
                .clamp(1, 200);
            let runs = history(&root, name, limit);
            let shared = state.shared.lock().expect("shared");
            let cfg = shared
                .config
                .project(name)
                .filter(|p| enabled(&shared) && p.public);
            cfg.map(|p| Value::Array(runs.iter().map(|r| run_json(r, p.public_commits)).collect()))
        }
        ["api", "runs", id] => guest_run(state, id)
            .as_ref()
            .map(|r| guest_run_json(state, r)),
        ["api", "runs", id, "steps", index, "log"] => {
            let (Some(run), Ok(index)) = (guest_run(state, id), index.parse()) else {
                return missing();
            };
            let Some(path) = guest_log_path(state, &run, index) else {
                return missing();
            };
            let response = read_log(&path, params);
            return if guest_logs_allowed(state, &run.project) {
                response
            } else {
                missing()
            };
        }
        _ => return error_response(403, "forbidden"),
    };
    result.map_or_else(missing, |body| json_response(200, &body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_runs_must_match_both_directory_and_filename() {
        let root = tempfile::tempdir().unwrap();
        let mut run = Run::new("private", "abcdef", "hidden".into(), Trigger::Poll, vec![]);
        let file = model::run_json_path(root.path(), "public", "visible");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        for (project, id, expected) in [
            ("private", "visible", false),
            ("public", "wrong", false),
            ("public", "visible", true),
        ] {
            run.project = project.into();
            run.id = id.into();
            std::fs::write(&file, serde_json::to_vec(&run).unwrap()).unwrap();
            assert_eq!(
                disk_run(root.path(), "public", "visible").is_some(),
                expected
            );
        }
        assert!(!run_json(&run, false).to_string().contains("hidden"));
        for alias in ["../private", "a:b", "a.", "a ", "a\\b"] {
            assert!(!safe_name(alias));
        }
    }
}
