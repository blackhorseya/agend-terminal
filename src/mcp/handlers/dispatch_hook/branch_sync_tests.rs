//! Binding an existing local branch must never drop unpushed commits, and a
//! failed bind must leave the ref where it found it. Every case goes through a
//! real MCP entry (`repo checkout`, `bind_self`, `send kind=task`).

use crate::identity::Sender;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

const AGENT: &str = "dev-sync";
const BRANCH: &str = "fix/sync-fixture";

struct Fixture {
    home: PathBuf,
    repo: PathBuf,
    base: String,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.home).ok();
    }
}

fn git_in(repo: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(repo)
        .env("AGEND_GIT_BYPASS", "1")
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .output()
        .expect("git spawn");
    assert!(out.status.success(), "git {args:?} failed: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let home = std::env::temp_dir().join(format!(
            "agend-branch-sync-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        let repo = crate::paths::workspace_dir(&home).join(AGENT);
        std::fs::create_dir_all(&repo).expect("repo dir");
        git_in(&repo, &["init", "-b", "main"]);
        git_in(&repo, &["commit", "--allow-empty", "-m", "init"]);
        // Unreachable on purpose: the remote-tracking refs below are the
        // whole "remote", and no test touches the network.
        git_in(
            &repo,
            &["remote", "add", "origin", "file:///dev/null/agend-sync"],
        );
        let base = git_in(&repo, &["rev-parse", "HEAD"]);
        git_in(&repo, &["update-ref", "refs/remotes/origin/main", &base]);
        std::fs::write(
            crate::fleet::fleet_yaml_path(&home),
            format!(
                "instances:\n  {AGENT}:\n    backend: claude\n    working_directory: {}\n",
                repo.display()
            ),
        )
        .expect("fleet.yaml");
        Self { home, repo, base }
    }

    fn commit(&self, parent: &str, message: &str) -> String {
        let tree = git_in(&self.repo, &["rev-parse", &format!("{parent}^{{tree}}")]);
        git_in(
            &self.repo,
            &["commit-tree", &tree, "-p", parent, "-m", message],
        )
    }

    fn set_local(&self, sha: &str) {
        git_in(
            &self.repo,
            &["update-ref", &format!("refs/heads/{BRANCH}"), sha],
        );
    }

    fn set_origin(&self, sha: &str) {
        let name = format!("refs/remotes/origin/{BRANCH}");
        git_in(&self.repo, &["update-ref", &name, sha]);
    }

    /// Every write to the local branch ref leaves a reflog line, so this counts
    /// writes, not just the final value.
    fn local_ref_writes(&self) -> usize {
        git_in(
            &self.repo,
            &[
                "reflog",
                "show",
                "--format=%H",
                &format!("refs/heads/{BRANCH}"),
            ],
        )
        .lines()
        .count()
    }

    /// A child of `parent` whose tree adds a submodule that can never be cloned.
    fn commit_with_broken_submodule(&self, parent: &str) -> String {
        let index = self.home.join("scratch-index");
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(&self.repo)
                .env("AGEND_GIT_BYPASS", "1")
                .env("GIT_INDEX_FILE", &index)
                .env("GIT_AUTHOR_NAME", "test")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "test")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .output()
                .expect("git spawn");
            assert!(out.status.success(), "git {args:?} failed: {out:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        let modules = self.home.join("gitmodules");
        std::fs::write(
            &modules,
            "[submodule \"sub\"]\n\tpath = sub\n\turl = /nonexistent/agend-broken-submodule\n",
        )
        .expect("gitmodules");
        let blob = git(&["hash-object", "-w", &modules.display().to_string()]);
        git(&["read-tree", parent]);
        git(&[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("100644,{blob},.gitmodules"),
        ]);
        git(&[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{parent},sub"),
        ]);
        let tree = git(&["write-tree"]);
        git(&[
            "commit-tree",
            &tree,
            "-p",
            parent,
            "-m",
            "add broken submodule",
        ])
    }

    fn local_tip(&self) -> String {
        git_in(&self.repo, &["rev-parse", &format!("refs/heads/{BRANCH}")])
    }

    /// local = origin + one unpushed commit. Returns (local, origin).
    fn ahead(&self) -> (String, String) {
        let origin = self.commit(&self.base, "pushed");
        let local = self.commit(&origin, "unpushed");
        self.set_origin(&origin);
        self.set_local(&local);
        (local, origin)
    }

    /// origin = local + one commit. Returns (local, origin).
    fn behind(&self) -> (String, String) {
        let local = self.commit(&self.base, "old");
        let origin = self.commit(&local, "new");
        self.set_origin(&origin);
        self.set_local(&local);
        (local, origin)
    }

    fn checkout(&self, extra: Value) -> Value {
        let mut args = json!({
            "repository_path": self.repo.display().to_string(),
            "branch": BRANCH,
            "bind": true,
        });
        for (k, v) in extra.as_object().expect("object") {
            args[k] = v.clone();
        }
        crate::mcp::handlers::ci::handle_checkout_repo(&self.home, &args, AGENT)
    }

    fn bind_self(&self) -> Value {
        crate::mcp::handlers::worktree::handle_bind_self(
            &self.home,
            &json!({"branch": BRANCH, "repository_path": self.repo.display().to_string()}),
            &Sender::new(AGENT),
        )
    }

    fn occupy_branch_as_other_agent(&self) {
        let worktree = self.home.join("other-wt");
        std::fs::create_dir_all(&worktree).expect("other wt");
        let source = self.repo.canonicalize().expect("canonical repo");
        crate::binding::bind_full_with_provenance(
            &self.home, "other", "", BRANCH, &worktree, &source, false, None, false,
        )
        .expect("bind other");
    }
}

fn assert_relation(resp: &Value, state: &str, local: &str, origin: &str) {
    assert_eq!(
        resp["local_vs_origin"],
        json!({"state": state, "local_sha": local, "origin_sha": origin}),
        "response must label the local/origin relation: {resp}"
    );
}

#[test]
fn checkout_keeps_unpushed_commit_when_expected_head_is_local_tip() {
    let _guard = crate::mcp::handlers::fleet_test_guard();
    let fx = Fixture::new("incident");
    let (local, origin) = fx.ahead();

    let resp = fx.checkout(json!({"expected_head": local}));

    assert_eq!(fx.local_tip(), local, "unpushed commit dropped: {resp}");
    assert!(resp.get("error").is_none(), "must succeed: {resp}");
    assert_relation(&resp, "local_ahead", &local, &origin);
}

#[test]
fn checkout_keeps_diverged_local_branch() {
    let _guard = crate::mcp::handlers::fleet_test_guard();
    let fx = Fixture::new("diverged");
    let local = fx.commit(&fx.base, "mine");
    let origin = fx.commit(&fx.base, "theirs");
    fx.set_local(&local);
    fx.set_origin(&origin);

    let resp = fx.checkout(json!({}));

    assert_eq!(fx.local_tip(), local, "diverged work dropped: {resp}");
    assert!(resp.get("error").is_none(), "must succeed: {resp}");
    assert_relation(&resp, "diverged", &local, &origin);
}

#[test]
fn checkout_keeps_local_branch_when_ancestry_is_undecidable() {
    let _guard = crate::mcp::handlers::fleet_test_guard();
    let fx = Fixture::new("unknown");
    let local = fx.commit(&fx.base, "mine");
    fx.set_local(&local);
    // A blob makes `merge-base --is-ancestor` exit 128, neither yes nor no.
    std::fs::write(fx.repo.join("blob"), "x").expect("blob file");
    let blob = git_in(&fx.repo, &["hash-object", "-w", "blob"]);
    fx.set_origin(&blob);

    let resp = fx.checkout(json!({}));

    assert_eq!(fx.local_tip(), local, "ref moved on unknown: {resp}");
    assert!(resp.get("error").is_none(), "must succeed: {resp}");
    assert_relation(&resp, "unknown", &local, &blob);
}

#[test]
fn checkout_advances_behind_branch_without_label() {
    let _guard = crate::mcp::handlers::fleet_test_guard();
    let fx = Fixture::new("behind-ok");
    let (_, origin) = fx.behind();

    let resp = fx.checkout(json!({}));

    assert!(resp.get("error").is_none(), "must succeed: {resp}");
    assert_eq!(fx.local_tip(), origin, "success keeps the advance");
    assert!(resp.get("local_vs_origin").is_none(), "{resp}");
}

#[test]
fn checkout_restores_ref_on_expected_head_drift() {
    let _guard = crate::mcp::handlers::fleet_test_guard();
    let fx = Fixture::new("drift");
    let (local, _) = fx.behind();

    let resp = fx.checkout(json!({"expected_head": local}));

    assert_eq!(resp["code"], "expected_head_drift", "{resp}");
    assert_eq!(fx.local_tip(), local, "ref not restored: {resp}");
}

#[test]
fn checkout_never_writes_ref_when_another_agent_holds_the_branch() {
    let _guard = crate::mcp::handlers::fleet_test_guard();
    let fx = Fixture::new("conflict");
    let (local, _) = fx.behind();
    fx.occupy_branch_as_other_agent();
    let writes = fx.local_ref_writes();

    let resp = fx.checkout(json!({}));

    assert_eq!(resp["code"], "cross_agent_conflict", "{resp}");
    assert_eq!(fx.local_tip(), local, "{resp}");
    assert_eq!(
        fx.local_ref_writes(),
        writes,
        "the ref was written (and put back) while another agent held the lease: {resp}"
    );
}

#[test]
fn checkout_restores_ref_advanced_to_from_ref_on_failure() {
    let _guard = crate::mcp::handlers::fleet_test_guard();
    let fx = Fixture::new("from-ref");
    // Never pushed: no origin/<branch>, so the #2107 arm advances to from_ref.
    let local = fx.base.clone();
    let newer = fx.commit(&fx.base, "base moved");
    git_in(
        &fx.repo,
        &["update-ref", "refs/remotes/origin/main", &newer],
    );
    fx.set_local(&local);

    // expected_head passes the pre-check against the old tip, then drifts once
    // provisioning has advanced the ref.
    let resp = fx.checkout(json!({"expected_head": local}));

    assert_eq!(resp["code"], "expected_head_drift", "{resp}");
    assert_eq!(fx.local_tip(), local, "ref not restored: {resp}");
}

#[test]
fn bind_self_keeps_unpushed_commit_and_labels_it() {
    let _guard = crate::mcp::handlers::fleet_test_guard();
    let fx = Fixture::new("bind-ahead");
    let (local, origin) = fx.ahead();

    let resp = fx.bind_self();

    assert_eq!(fx.local_tip(), local, "unpushed commit dropped: {resp}");
    assert_eq!(resp["bound"], true, "{resp}");
    assert_relation(&resp, "local_ahead", &local, &origin);
}

#[test]
fn bind_self_restores_ref_when_bind_fails() {
    let _guard = crate::mcp::handlers::fleet_test_guard();
    let fx = Fixture::new("bind-fail");
    let (local, _) = fx.behind();
    let _seam = super::bind_test_seam::install(|| Some("injected".to_string()));

    let resp = fx.bind_self();

    assert!(resp.get("error").is_some(), "seam must fail: {resp}");
    assert_eq!(fx.local_tip(), local, "ref not restored: {resp}");
}

#[test]
fn send_task_keeps_unpushed_commit_and_labels_it() {
    let _guard = crate::mcp::handlers::fleet_test_guard();
    let fx = Fixture::new("send-ahead");
    let (local, origin) = fx.ahead();

    let runtime = crate::mcp::handlers::dispatch::RuntimeContext {
        registry: Default::default(),
        configs: Default::default(),
        externals: Default::default(),
        capability: crate::api::RestartCapability::Daemon,
        app_restart: None,
        post_flush: None,
        notifier: None,
        shutdown: None,
    };
    let resp = crate::mcp::handlers::comms::handle_delegate_task(
        &fx.home,
        &json!({
            "instance": AGENT,
            "message": "do the thing",
            "task": "do the thing",
            "request_kind": "task",
            "branch": BRANCH,
            "review_class": "single",
        }),
        &Sender::new("lead"),
        Some(&runtime),
    );

    assert_eq!(fx.local_tip(), local, "unpushed commit dropped: {resp}");
    assert_relation(&resp, "local_ahead", &local, &origin);
}

/// A reused live worktree provisions nothing, so a failed expected_head check
/// on it must not reach any branch restore/delete.
#[test]
fn reused_bind_with_wrong_expected_head_keeps_the_branch() {
    let _guard = crate::mcp::handlers::fleet_test_guard();
    let fx = Fixture::new("reused");
    let (local, _) = fx.ahead();
    let first = fx.bind_self();
    assert_eq!(first["bound"], true, "{first}");

    let again = super::dispatch_auto_bind_lease_with_source_and_chain(
        &fx.home,
        AGENT,
        "",
        BRANCH,
        None,
        Some(&fx.repo),
        Some(&fx.base),
        &[],
        None,
        false,
    );

    assert!(again.is_err(), "wrong expected_head must fail");
    assert_eq!(fx.local_tip(), local);
}

/// The reused tree is reset to the advanced tip before submodule init fails, so
/// the ref must stay there: moving it back would leave the live worktree with a
/// whole tree of phantom staged changes.
#[test]
fn checkout_reuse_keeps_advance_when_submodule_init_fails_after_sync() {
    let _guard = crate::mcp::handlers::fleet_test_guard();
    let fx = Fixture::new("reuse-sm");
    let old = fx.commit(&fx.base, "old");
    fx.set_local(&old);
    let first = fx.checkout(json!({}));
    assert!(first.get("error").is_none(), "{first}");
    let worktree = PathBuf::from(first["path"].as_str().expect("path"));
    let newer = fx.commit_with_broken_submodule(&old);
    fx.set_origin(&newer);

    let resp = fx.checkout(json!({}));

    assert_eq!(resp["code"], "reuse_submodule_init_failed", "{resp}");
    assert_eq!(fx.local_tip(), newer, "advance undone under a synced tree");
    assert_eq!(git_in(&worktree, &["rev-parse", "HEAD"]), newer);
    assert_eq!(
        git_in(&worktree, &["diff", "--cached", "--name-only"]),
        "",
        "worktree shows phantom staged changes"
    );
}

fn dispatch_with_expected_head(fx: &Fixture, expected: &str) -> Result<(), super::DispatchError> {
    super::dispatch_auto_bind_lease_with_source_and_chain(
        &fx.home,
        AGENT,
        "",
        BRANCH,
        None,
        Some(&fx.repo),
        Some(expected),
        &[],
        None,
        false,
    )
    .map(|_| ())
}

#[test]
fn dispatch_exact_head_failure_deletes_ref_materialized_from_origin() {
    let _guard = crate::mcp::handlers::fleet_test_guard();
    let fx = Fixture::new("materialized");
    let origin = fx.commit(&fx.base, "pushed");
    fx.set_origin(&origin);

    let result = dispatch_with_expected_head(&fx, &fx.base);

    assert!(result.is_err(), "wrong expected_head must fail");
    assert!(
        std::process::Command::new("git")
            .args(["rev-parse", "--verify", &format!("refs/heads/{BRANCH}")])
            .current_dir(&fx.repo)
            .env("AGEND_GIT_BYPASS", "1")
            .output()
            .expect("git")
            .status
            .code()
            != Some(0),
        "a ref this dispatch brought into being must not outlive the failure"
    );
}

#[test]
fn dispatch_exact_head_failure_keeps_preexisting_local_branch() {
    let _guard = crate::mcp::handlers::fleet_test_guard();
    let fx = Fixture::new("preexisting");
    let (local, _) = fx.ahead();

    let result = dispatch_with_expected_head(&fx, &fx.base);

    assert!(result.is_err(), "wrong expected_head must fail");
    assert_eq!(
        fx.local_tip(),
        local,
        "a branch that was already there was removed"
    );
}
