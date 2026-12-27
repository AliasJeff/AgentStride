#![allow(dead_code)]

use std::{
    path::{Path, PathBuf},
    process::{Command, Output},
};

use serde_json::Value;
use tempfile::TempDir;

pub const AS: &str = env!("CARGO_BIN_EXE_as");

pub struct Project {
    dir: TempDir,
}

impl Project {
    pub fn new() -> Self {
        let dir = tempdir();
        let root = dir.path();
        git(root, &["init", "-q"]);
        git(root, &["config", "user.email", "test@example.com"]);
        git(root, &["config", "user.name", "AgentStride Test"]);
        let project = Self { dir };
        let output = project.run(&["init", "--json"]);
        assert!(
            output.status.success(),
            "as init failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        project
    }

    pub fn root(&self) -> &Path {
        self.dir.path()
    }

    pub fn workspace(&self) -> PathBuf {
        self.root().join(".agent-stride")
    }

    pub fn run(&self, args: &[&str]) -> Output {
        Command::new(AS)
            .arg("--workspace")
            .arg(self.root())
            .args(args)
            .current_dir(self.root())
            .output()
            .expect("run as")
    }

    pub fn json(&self, args: &[&str]) -> Value {
        let output = self.run(args);
        assert!(
            output.status.success(),
            "as {args:?} failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).expect("valid json output")
    }

    pub fn add(&self, title: &str) -> String {
        let value = self.json(&["add", title, "--json"]);
        value["id"].as_str().expect("issue id").to_owned()
    }

    pub fn link(&self, source: &str, blocker: &str) {
        self.json(&["link", source, "--blocks", blocker, "--json"]);
    }

    pub fn commit_plan(&self, message: &str) -> String {
        self.json(&["plan", "export", "--json"]);
        git(self.root(), &["add", ".tasks"]);
        git(self.root(), &["commit", "-qm", message]);
        let output = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(self.root())
            .output()
            .expect("git rev-parse");
        assert!(output.status.success());
        String::from_utf8(output.stdout)
            .expect("utf8 revision")
            .trim()
            .to_owned()
    }

    pub fn state(&self, run_id: &str) -> Value {
        self.json(&["runtime", "show", run_id, "--json"])
    }

    pub fn events(&self, run_id: &str) -> Vec<Value> {
        let value = self.json(&[
            "runtime", "events", run_id, "--since", "0", "--limit", "1000", "--json",
        ]);
        value["events"].as_array().cloned().unwrap_or_default()
    }

    pub fn verify_report(&self) -> Value {
        self.json(&["up", "--once", "--json"])
    }
}

pub fn tempdir() -> TempDir {
    tempfile::tempdir().expect("temporary directory")
}

pub fn git(root: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(root)
        .status()
        .expect("git should run");
    assert!(status.success(), "git command failed: {args:?}");
}

pub fn sleep_ms(milliseconds: u64) {
    std::thread::sleep(std::time::Duration::from_millis(milliseconds));
}
