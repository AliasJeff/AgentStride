use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use crate::{
    domain::IssueId,
    plan::{GitRepository, PlanGraph},
    process,
    runtime::TaskId,
    runtime::agent_worker::{
        AgentContext, AgentOutcome, AgentSession, AgentWorker, AgentWorkerError, ErrorKind,
    },
    store::RuntimeTaskLease,
};

const SUMMARY_LIMIT: usize = 8_000;
const MESSAGE_LIMIT: usize = 4_000;
const OUTPUT_TAIL_LIMIT: usize = 2_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PromptMode {
    Stdin,
    Arg,
}

#[derive(Debug, Clone)]
enum Flavor {
    Codex { model: Option<String> },
    Claude { model: Option<String> },
    Generic { args: Vec<String> },
}

#[derive(Debug, Clone)]
pub struct CliAgentWorker {
    name: String,
    program: String,
    flavor: Flavor,
    prompt_mode: PromptMode,
    cwd: PathBuf,
    workspace_dir: PathBuf,
    artifacts_dir: PathBuf,
    timeout: Duration,
    lease_seconds: i64,
    worktree: bool,
}

struct Worktree {
    path: PathBuf,
    branch: String,
    base_revision: String,
}

impl CliAgentWorker {
    pub fn codex(
        project_root: &Path,
        workspace: &Path,
        lease_seconds: i64,
        timeout_seconds: u64,
        model: Option<String>,
    ) -> Result<Self, AgentWorkerError> {
        Self::new(
            "codex",
            "codex",
            Flavor::Codex { model },
            PromptMode::Stdin,
            project_root,
            workspace,
            lease_seconds,
            timeout_seconds,
        )
    }

    pub fn claude(
        project_root: &Path,
        workspace: &Path,
        lease_seconds: i64,
        timeout_seconds: u64,
        model: Option<String>,
    ) -> Result<Self, AgentWorkerError> {
        Self::new(
            "claude",
            "claude",
            Flavor::Claude { model },
            PromptMode::Arg,
            project_root,
            workspace,
            lease_seconds,
            timeout_seconds,
        )
    }

    pub fn from_command(
        project_root: &Path,
        workspace: &Path,
        lease_seconds: i64,
        timeout_seconds: u64,
        command_line: &str,
    ) -> Result<Self, AgentWorkerError> {
        let tokens = split_command_line(command_line)?;
        let program = tokens
            .first()
            .ok_or_else(|| provider_error("agent command must not be empty"))?
            .clone();
        let args = tokens.into_iter().skip(1).collect();
        Self::new(
            "cli",
            &program,
            Flavor::Generic { args },
            PromptMode::Stdin,
            project_root,
            workspace,
            lease_seconds,
            timeout_seconds,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn new(
        name: &str,
        program: &str,
        flavor: Flavor,
        prompt_mode: PromptMode,
        project_root: &Path,
        workspace: &Path,
        lease_seconds: i64,
        timeout_seconds: u64,
    ) -> Result<Self, AgentWorkerError> {
        if program.trim().is_empty() {
            return Err(provider_error("agent program must not be empty"));
        }
        if lease_seconds <= 0 {
            return Err(provider_error("lease seconds must be greater than zero"));
        }
        if timeout_seconds == 0 {
            return Err(provider_error("agent timeout must be greater than zero"));
        }
        Ok(Self {
            name: name.to_owned(),
            program: program.to_owned(),
            flavor,
            prompt_mode,
            cwd: project_root.to_path_buf(),
            workspace_dir: workspace.to_path_buf(),
            artifacts_dir: workspace.join("agents"),
            timeout: Duration::from_secs(timeout_seconds),
            lease_seconds,
            worktree: false,
        })
    }

    pub fn with_worktree(mut self, enabled: bool) -> Self {
        self.worktree = enabled;
        self
    }

    fn command(&self, cwd: &Path, prompt: &str, last_message_path: &Path) -> Command {
        let mut command = Command::new(&self.program);
        match &self.flavor {
            Flavor::Codex { model } => {
                command
                    .arg("exec")
                    .arg("--cd")
                    .arg(cwd)
                    .arg("--sandbox")
                    .arg("workspace-write")
                    .arg("--output-last-message")
                    .arg(last_message_path);
                if let Some(model) = model {
                    command.arg("--model").arg(model);
                }
                command.arg("-");
            }
            Flavor::Claude { model } => {
                command
                    .arg("-p")
                    .arg("--output-format")
                    .arg("json")
                    .arg("--permission-mode")
                    .arg("acceptEdits")
                    .arg("--no-session-persistence");
                if let Some(model) = model {
                    command.arg("--model").arg(model);
                }
            }
            Flavor::Generic { args } => {
                command.args(args);
            }
        }
        if self.prompt_mode == PromptMode::Arg {
            command.arg(prompt);
        }
        command
    }

    #[allow(clippy::too_many_arguments)]
    fn finish(
        &self,
        status: ExitStatus,
        lease: &RuntimeTaskLease,
        outcome_path: &Path,
        last_message_path: &Path,
        stdout_path: &Path,
        stderr_path: &Path,
        started: Instant,
    ) -> Result<AgentOutcome, AgentWorkerError> {
        if let Ok(raw) = fs::read_to_string(outcome_path)
            && let Ok(outcome) = serde_json::from_str::<AgentOutcome>(&raw)
        {
            return Ok(outcome);
        }
        let stdout = fs::read_to_string(stdout_path).unwrap_or_default();
        let stderr = fs::read_to_string(stderr_path).unwrap_or_default();
        let duration_ms = started.elapsed().as_millis() as u64;
        if status.success() {
            let summary = read_summary(last_message_path, &stdout, &self.flavor);
            return Ok(AgentOutcome::Completed {
                result: json!({
                    "agent": self.name,
                    "exit_code": status.code(),
                    "summary": truncate(&summary, SUMMARY_LIMIT),
                    "log": stdout_path.display().to_string(),
                    "error_log": stderr_path.display().to_string(),
                    "duration_ms": duration_ms,
                    "run_id": lease.run_id.as_str(),
                    "task_id": lease.task_id.as_str(),
                    "attempt": lease.attempt,
                }),
            });
        }
        let code = status
            .code()
            .map(|code| code.to_string())
            .unwrap_or_else(|| "signal".to_owned());
        let detail = tail(&stderr, OUTPUT_TAIL_LIMIT);
        let detail = if detail.trim().is_empty() {
            tail(&stdout, OUTPUT_TAIL_LIMIT).trim().to_owned()
        } else {
            detail.trim().to_owned()
        };
        let message = format!("agent `{}` exited with {code}: {detail}", self.name);
        let kind = if looks_transient(&format!("{stderr}\n{stdout}")) {
            ErrorKind::Transient
        } else {
            ErrorKind::Permanent
        };
        Ok(AgentOutcome::Failed {
            kind,
            message: truncate(&message, MESSAGE_LIMIT),
        })
    }
}

impl AgentWorker for CliAgentWorker {
    fn execute(
        &mut self,
        lease: &RuntimeTaskLease,
        session: &mut AgentSession<'_>,
    ) -> Result<AgentOutcome, AgentWorkerError> {
        let context = session.context(lease)?;
        fs::create_dir_all(&self.artifacts_dir)?;
        let base = format!(
            "{}-{}-{}",
            sanitize(lease.run_id.as_str()),
            sanitize(lease.task_id.as_str()),
            lease.attempt
        );
        let stdout_path = self.artifacts_dir.join(format!("{base}.stdout.log"));
        let stderr_path = self.artifacts_dir.join(format!("{base}.stderr.log"));
        let last_message_path = self.artifacts_dir.join(format!("{base}.last.txt"));
        let outcome_path = self.artifacts_dir.join(format!("{base}.outcome.json"));
        let prompt_path = self.artifacts_dir.join(format!("{base}.prompt.txt"));
        let _ = fs::remove_file(&outcome_path);
        let _ = fs::remove_file(&last_message_path);

        let graph =
            PlanGraph::from_git(&GitRepository::new(&self.cwd), &context.plan_revision).ok();
        let prepared_worktree = if self.worktree {
            let worktree = self.prepare_worktree(lease, &context)?;
            let upstream = session.commits_of(upstream_tasks(graph.as_ref(), lease))?;
            if let Some(conflict) = self.merge_upstream(&worktree, &upstream)? {
                return Ok(AgentOutcome::Failed {
                    kind: ErrorKind::Permanent,
                    message: conflict,
                });
            }
            Some(worktree)
        } else {
            None
        };
        let cwd = prepared_worktree
            .as_ref()
            .map(|worktree| worktree.path.clone())
            .unwrap_or_else(|| self.cwd.clone());

        let prompt = build_prompt(
            graph.as_ref(),
            &cwd,
            &context,
            lease,
            &outcome_path,
            prepared_worktree.is_some(),
        );
        // From a file, not a pipe: an agent that is slow to read its prompt
        // must not keep the worker from its heartbeats.
        fs::write(&prompt_path, &prompt)?;
        let stdout_file = fs::File::create(&stdout_path)?;
        let stderr_file = fs::File::create(&stderr_path)?;
        let mut command = self.command(&cwd, &prompt, &last_message_path);
        command
            .current_dir(&cwd)
            .stdin(if self.prompt_mode == PromptMode::Stdin {
                Stdio::from(fs::File::open(&prompt_path)?)
            } else {
                Stdio::null()
            })
            .stdout(Stdio::from(stdout_file))
            .stderr(Stdio::from(stderr_file))
            .env("AGENT_STRIDE_RUN_ID", lease.run_id.as_str())
            .env("AGENT_STRIDE_TASK_ID", lease.task_id.as_str())
            .env("AGENT_STRIDE_ATTEMPT", lease.attempt.to_string())
            .env("AGENT_STRIDE_PLAN_REVISION", &context.plan_revision)
            .env("AGENT_STRIDE_LEASE_UNTIL", &lease.lease_until)
            .env("AGENT_STRIDE_OUTCOME_FILE", &outcome_path);
        if let Ok(executable) = std::env::current_exe() {
            command.env("AGENT_STRIDE_CLI", executable);
        }
        if let Some(worktree) = &prepared_worktree {
            command.env("AGENT_STRIDE_WORKTREE", &worktree.path);
        }

        process::listen_for_stop();
        let mut child = process::own_tree(&mut command).spawn()?;

        let started = Instant::now();
        let heartbeat_every =
            Duration::from_millis(((self.lease_seconds * 1000) / 3).max(100) as u64);
        let mut next_heartbeat = Instant::now() + heartbeat_every;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    let outcome = self.finish(
                        status,
                        lease,
                        &outcome_path,
                        &last_message_path,
                        &stdout_path,
                        &stderr_path,
                        started,
                    )?;
                    if let Some(worktree) = prepared_worktree.as_ref() {
                        return self.settle_worktree(outcome, worktree, lease, &context, session);
                    }
                    return Ok(outcome);
                }
                Ok(None) => {}
                Err(error) => {
                    process::kill_tree(&mut child);
                    return Err(AgentWorkerError::Process(error));
                }
            }
            // The task goes back to the queue now, and at no cost to it,
            // instead of when its lease runs out.
            if process::stop_requested() {
                process::kill_tree(&mut child);
                return Ok(AgentOutcome::HandedOff {
                    to_worker: None,
                    summary: "the worker was asked to stop".to_owned(),
                    artifacts: String::new(),
                    next_step: "continue from the latest checkpoint".to_owned(),
                });
            }
            if started.elapsed() >= self.timeout {
                process::kill_tree(&mut child);
                return Ok(AgentOutcome::Failed {
                    kind: ErrorKind::Transient,
                    message: format!(
                        "agent command timed out after {} seconds",
                        self.timeout.as_secs()
                    ),
                });
            }
            if Instant::now() >= next_heartbeat {
                let now = now_rfc3339()?;
                let lease_until = add_seconds_rfc3339(&now, self.lease_seconds)?;
                if let Err(error) = session.heartbeat(&now, &lease_until) {
                    process::kill_tree(&mut child);
                    return Err(AgentWorkerError::LeaseLost {
                        message: error.to_string(),
                    });
                }
                next_heartbeat = Instant::now() + heartbeat_every;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
}

impl CliAgentWorker {
    /// A worktree is a cache of a commit: the plan revision to begin with,
    /// and from the first checkpoint on the commit that was made for it. So
    /// a later step, or a later attempt, goes on from what the checkpoint
    /// says is done.
    fn prepare_worktree(
        &self,
        lease: &RuntimeTaskLease,
        context: &AgentContext,
    ) -> Result<Worktree, AgentWorkerError> {
        let worktrees_dir = self.workspace_dir.join("worktrees");
        fs::create_dir_all(&worktrees_dir)?;
        let run_slug = sanitize(lease.run_id.as_str());
        let task_slug = sanitize(lease.task_id.as_str());
        let checkpoint = context
            .checkpoint
            .as_ref()
            .and_then(|checkpoint| checkpoint["worktree"]["commit"].as_str());
        let worktree = Worktree {
            path: worktrees_dir.join(format!("{run_slug}-{task_slug}-a{}", lease.attempt)),
            branch: format!("agent-stride/{run_slug}/{task_slug}-a{}", lease.attempt),
            base_revision: checkpoint.unwrap_or(&context.plan_revision).to_owned(),
        };
        if worktree.path.exists() {
            // Left by this attempt's last step, build output and all.
            let head = self.git_capture(&worktree.path, &["rev-parse", "HEAD"]);
            if checkpoint.is_some_and(|commit| head.is_ok_and(|head| head.trim() == commit)) {
                return Ok(worktree);
            }
            self.remove_worktree(&worktree);
        }
        self.git_capture(
            &self.cwd,
            &[
                "worktree",
                "add",
                "--detach",
                &worktree.path.to_string_lossy(),
                &worktree.base_revision,
            ],
        )?;
        Ok(worktree)
    }

    /// Bring in what the tasks before this one committed. Two of them may
    /// have changed the same lines; which of them is right is not for the
    /// runtime to say, so that is reported and nothing is run.
    fn merge_upstream(
        &self,
        worktree: &Worktree,
        commits: &[String],
    ) -> Result<Option<String>, AgentWorkerError> {
        for commit in commits {
            let Err(error) =
                self.git_commit_capture(&worktree.path, &["merge", "--quiet", "--no-edit", commit])
            else {
                continue;
            };
            let conflicts =
                self.git_capture(&worktree.path, &["diff", "--name-only", "--diff-filter=U"])?;
            if conflicts.trim().is_empty() {
                return Err(error);
            }
            return Ok(Some(format!(
                "upstream commit {commit} conflicts with the others in: {}\n(worktree kept at {})",
                conflicts.trim().replace('\n', ", "),
                worktree.path.display()
            )));
        }
        Ok(None)
    }

    /// Keep what the attempt did, wherever it stopped. Only a failed attempt
    /// is left as it is, for someone to look at.
    fn settle_worktree(
        &self,
        outcome: AgentOutcome,
        worktree: &Worktree,
        lease: &RuntimeTaskLease,
        context: &AgentContext,
        session: &mut AgentSession<'_>,
    ) -> Result<AgentOutcome, AgentWorkerError> {
        Ok(match outcome {
            AgentOutcome::Completed { result } => {
                let record = self.commit_worktree(worktree, lease)?;
                self.remove_worktree(worktree);
                AgentOutcome::Completed {
                    result: with_worktree_record(result, record),
                }
            }
            AgentOutcome::Checkpointed { progress } => AgentOutcome::Checkpointed {
                progress: with_worktree_record(progress, self.commit_worktree(worktree, lease)?),
            },
            AgentOutcome::HandedOff { .. } => {
                let record = self.commit_worktree(worktree, lease)?;
                let progress = context.checkpoint.clone().unwrap_or_else(|| json!({}));
                session.checkpoint_task(with_worktree_record(progress, record), &now_rfc3339()?)?;
                outcome
            }
            AgentOutcome::Failed { kind, message } => AgentOutcome::Failed {
                kind,
                message: format!("{message}\n(worktree kept at {})", worktree.path.display()),
            },
            other => other,
        })
    }

    /// Commit whatever the agent changed to the attempt's branch, and say
    /// where it is.
    fn commit_worktree(
        &self,
        worktree: &Worktree,
        lease: &RuntimeTaskLease,
    ) -> Result<Value, AgentWorkerError> {
        let status = self.git_capture(&worktree.path, &["status", "--porcelain"])?;
        if !status.trim().is_empty() {
            self.git_capture(&worktree.path, &["add", "-A"])?;
            let message = format!(
                "agent-stride: {} attempt {}",
                lease.task_id.as_str(),
                lease.attempt
            );
            self.git_commit_capture(&worktree.path, &["commit", "-qm", &message])?;
        }
        let head = self.git_capture(&worktree.path, &["rev-parse", "HEAD"])?;
        let commit = head.trim();
        self.git_capture(&self.cwd, &["branch", "-f", &worktree.branch, commit])?;
        Ok(json!({
            "isolated": true,
            "branch": worktree.branch,
            "commit": commit,
            "base_revision": worktree.base_revision,
        }))
    }

    fn remove_worktree(&self, worktree: &Worktree) {
        let path = worktree.path.to_string_lossy();
        if self
            .git_capture(&self.cwd, &["worktree", "remove", "--force", &path])
            .is_err()
        {
            let _ = fs::remove_dir_all(&worktree.path);
            let _ = self.git_capture(&self.cwd, &["worktree", "prune"]);
        }
    }

    /// Git, for the commands that write commits: they need an author.
    fn git_commit_capture(
        &self,
        directory: &Path,
        args: &[&str],
    ) -> Result<String, AgentWorkerError> {
        let mut signed = vec![
            "-c",
            "user.name=AgentStride",
            "-c",
            "user.email=agent-stride@local",
        ];
        signed.extend(args);
        self.git_capture(directory, &signed)
    }

    fn git_capture(&self, directory: &Path, args: &[&str]) -> Result<String, AgentWorkerError> {
        let output = Command::new("git")
            .arg("-C")
            .arg(directory)
            .args(args)
            .output()?;
        if !output.status.success() {
            return Err(provider_error(format!(
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }
}

/// The tasks whose work this one builds on.
fn upstream_tasks(graph: Option<&PlanGraph>, lease: &RuntimeTaskLease) -> Vec<TaskId> {
    let Some((graph, issue_id)) = graph.zip(IssueId::new(lease.task_id.to_string()).ok()) else {
        return Vec::new();
    };
    graph
        .blockers(&issue_id)
        .into_iter()
        .filter_map(|blocker| TaskId::new(blocker.to_string()).ok())
        .collect()
}

/// Agents may report anything, not only an object.
fn with_worktree_record(value: Value, record: Value) -> Value {
    let mut value = if value.is_object() {
        value
    } else {
        json!({ "value": value })
    };
    value["worktree"] = record;
    value
}

fn build_prompt(
    graph: Option<&PlanGraph>,
    cwd: &Path,
    context: &AgentContext,
    lease: &RuntimeTaskLease,
    outcome_path: &Path,
    isolated_worktree: bool,
) -> String {
    let issue_id = IssueId::new(context.task_id.to_string()).ok();
    let issue = issue_id
        .as_ref()
        .and_then(|id| graph.and_then(|graph| graph.issues.get(id)));
    let title = issue
        .map(|issue| issue.title.as_str())
        .unwrap_or("(title unavailable)");
    let description = issue
        .map(|issue| issue.description.as_str())
        .filter(|description| !description.trim().is_empty())
        .unwrap_or("(no description)");
    let checkpoint = context
        .checkpoint
        .as_ref()
        .map(|value| serde_json::to_string_pretty(value).unwrap_or_default())
        .unwrap_or_else(|| "none".to_owned());
    let recent_events = context
        .recent_events
        .iter()
        .rev()
        .take(10)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .map(|event| {
            format!(
                "- seq {} at {}: {}",
                event.seq,
                event.occurred_at,
                serde_json::to_string(&event.kind).unwrap_or_default()
            )
        })
        .collect::<Vec<_>>();
    let recent_events = if recent_events.is_empty() {
        "none".to_owned()
    } else {
        recent_events.join("\n")
    };

    format!(
        "You are a worker inside AgentStride, a durable execution runtime for long-running agent work.\n\n\
         Run: {}\n\
         Plan revision: {}\n\
         Task: {} {}\n\
         Attempt: {}\n\n\
         Task description:\n{}\n\n\
         Latest checkpoint:\n{}\n\n\
         Recent execution events:\n{}\n\n\
         Working directory: {}\n{}\n\
         Complete this task directly in the repository. Make the changes needed for this task, verify them if you can, and finish with a short summary of what you changed and anything left unresolved.\n\n\
         For external side effects that must run only once, run them through the AgentStride operations ledger:\n\
         $AGENT_STRIDE_CLI op run <operation-id> -- <command...>\n\
         Completed operations replay their stored output instead of running again. AGENT_STRIDE_RUN_ID and AGENT_STRIDE_TASK_ID are already set in the environment.\n\n\
         If you need to stop before completion, you may write a JSON object to this file (the runtime will read it):\n{}\n\
         Supported shapes include {{\"type\":\"checkpointed\",\"progress\":{{...}}}}, {{\"type\":\"failed\",\"kind\":\"transient\"|\"permanent\",\"message\":\"...\"}}, or {{\"type\":\"handed_off\",\"to_worker\":null,\"summary\":\"...\",\"artifacts\":\"...\",\"next_step\":\"...\"}}.\n\
         If you finish normally you do not need to write that file: exit code 0 means the task succeeded.\n",
        context.run_id.as_str(),
        context.plan_revision,
        context.task_id.as_str(),
        title,
        lease.attempt,
        description,
        checkpoint,
        recent_events,
        cwd.display(),
        if isolated_worktree {
            "This attempt runs in an isolated git worktree. Complete your changes there; the runtime records them on a named branch when the attempt finishes."
        } else {
            ""
        },
        outcome_path.display(),
    )
}

fn read_summary(last_message_path: &Path, stdout: &str, flavor: &Flavor) -> String {
    if let Ok(text) = fs::read_to_string(last_message_path)
        && !text.trim().is_empty()
    {
        return text.trim().to_owned();
    }
    if matches!(flavor, Flavor::Claude { .. })
        && let Ok(value) = serde_json::from_str::<Value>(stdout)
        && let Some(result) = value.get("result").and_then(Value::as_str)
    {
        return result.trim().to_owned();
    }
    tail(stdout, OUTPUT_TAIL_LIMIT).trim().to_owned()
}

fn looks_transient(output: &str) -> bool {
    let lower = output.to_ascii_lowercase();
    [
        "rate limit",
        "too many requests",
        " 429",
        "timed out",
        "timeout",
        "overloaded",
        "temporarily unavailable",
        "connection reset",
        "connection refused",
        "network error",
        "try again",
        " 500",
        " 502",
        " 503",
        " 504",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn tail(value: &str, limit: usize) -> &str {
    let trimmed = value.trim_end();
    let count = trimmed.chars().count();
    if count <= limit {
        return trimmed;
    }
    let skip = count - limit;
    let index = trimmed
        .char_indices()
        .nth(skip)
        .map(|(index, _)| index)
        .unwrap_or(0);
    &trimmed[index..]
}

fn truncate(value: &str, limit: usize) -> String {
    if value.chars().count() <= limit {
        return value.to_owned();
    }
    let mut truncated = value.chars().take(limit).collect::<String>();
    truncated.push_str("\n...[truncated]");
    truncated
}

fn sanitize(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '-' || character == '_' {
                character
            } else {
                '_'
            }
        })
        .collect()
}

fn split_command_line(input: &str) -> Result<Vec<String>, AgentWorkerError> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut chars = input.chars();
    while let Some(character) = chars.next() {
        match quote {
            Some(active) if character == active => quote = None,
            Some('"') if character == '\\' => {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            Some(_) => current.push(character),
            None if character == '\'' || character == '"' => quote = Some(character),
            None if character.is_whitespace() => {
                if !current.is_empty() {
                    args.push(std::mem::take(&mut current));
                }
            }
            None if character == '\\' => {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            None => current.push(character),
        }
    }
    if quote.is_some() {
        return Err(provider_error("agent command has an unterminated quote"));
    }
    if !current.is_empty() {
        args.push(current);
    }
    if args.is_empty() {
        return Err(provider_error("agent command must not be empty"));
    }
    Ok(args)
}

fn provider_error(message: impl Into<String>) -> AgentWorkerError {
    AgentWorkerError::Provider {
        message: message.into(),
    }
}

pub(crate) fn now_rfc3339() -> Result<String, AgentWorkerError> {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .map_err(|error| provider_error(format!("failed to format timestamp: {error}")))
}

pub(crate) fn add_seconds_rfc3339(
    timestamp: &str,
    seconds: i64,
) -> Result<String, AgentWorkerError> {
    let parsed = OffsetDateTime::parse(timestamp, &Rfc3339)
        .map_err(|error| provider_error(format!("invalid timestamp `{timestamp}`: {error}")))?;
    (parsed + time::Duration::seconds(seconds))
        .format(&Rfc3339)
        .map_err(|error| provider_error(format!("failed to format timestamp: {error}")))
}
