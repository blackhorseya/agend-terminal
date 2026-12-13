//! Moving an EXISTING local branch ahead of a bind, without ever dropping
//! commits and without leaving the move behind when the bind fails.
//!
//! Two rules hold for every ref write here: it only happens when the current tip
//! is an ancestor of the new one, and it is a compare-and-swap on the value that
//! decision was made from.

use super::{BranchProvision, DISPATCH_FETCH_TIMEOUT};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// The local branch holds something `origin/<branch>` does not (or git could
/// not say), so it was left where it was. Reported to the caller, never bound.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchRelation {
    /// `local_ahead`, `diverged`, `local_behind` (lost the CAS) or `unknown`.
    pub state: &'static str,
    pub local_sha: String,
    pub origin_sha: String,
}

impl BranchRelation {
    pub(crate) fn annotate(&self, resp: &mut Value) {
        resp["local_vs_origin"] = json!({
            "state": self.state,
            "local_sha": self.local_sha,
            "origin_sha": self.origin_sha,
        });
    }
}

/// Puts an advanced ref back unless the bind committed. Restores only while the
/// ref still holds the value written here.
#[derive(Debug)]
struct RefGuard {
    source: PathBuf,
    branch_ref: String,
    old: String,
    new: String,
    armed: bool,
}

impl Drop for RefGuard {
    fn drop(&mut self) {
        if self.armed && !cas(&self.source, &self.branch_ref, &self.old, &self.new) {
            tracing::warn!(
                branch_ref = %self.branch_ref, old = %self.old, new = %self.new,
                "could not restore branch ref after failed bind (it moved meanwhile?)"
            );
        }
    }
}

/// What syncing an existing branch leaves for the caller to settle. Dropping it
/// restores the ref, so every early return is covered without saying so.
#[derive(Debug, Default)]
#[must_use = "dropping BranchSync undoes the ref advance"]
pub(crate) struct BranchSync {
    guard: Option<RefGuard>,
    relation: Option<BranchRelation>,
}

impl BranchSync {
    /// The advance is now baked into a live worktree (its files were reset to the
    /// new tip), so undoing the ref would leave that tree with phantom changes.
    pub(crate) fn keep_advance(&mut self) {
        if let Some(guard) = self.guard.as_mut() {
            guard.armed = false;
        }
    }

    /// The bind succeeded: keep the advance.
    pub(crate) fn commit(mut self) -> Option<BranchRelation> {
        self.keep_advance();
        self.relation.take()
    }

    /// Settle against a JSON handler response: anything carrying `error` is a
    /// failed bind, anything else commits and gets the relation label.
    pub(crate) fn settle(self, mut resp: Value) -> Value {
        if resp.get("error").is_none() {
            if let Some(relation) = self.commit() {
                relation.annotate(&mut resp);
            }
        }
        resp
    }
}

fn rev_parse(source: &Path, rev: &str) -> Option<String> {
    let out = crate::git_helpers::git_bypass(source, &["rev-parse", "--verify", rev]).ok()?;
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !sha.is_empty()).then_some(sha)
}

/// `Some(true/false)` for git's exit 0/1, `None` when it could not decide.
fn is_ancestor(source: &Path, ancestor: &str, descendant: &str) -> Option<bool> {
    let args = ["merge-base", "--is-ancestor", ancestor, descendant];
    match crate::git_helpers::git_bypass(source, &args)
        .ok()?
        .status
        .code()
    {
        Some(0) => Some(true),
        Some(1) => Some(false),
        _ => None,
    }
}

fn cas(source: &Path, branch_ref: &str, new: &str, old: &str) -> bool {
    let args = ["update-ref", branch_ref, new, old];
    matches!(crate::git_helpers::git_bypass(source, &args), Ok(o) if o.status.success())
}

/// CAS `branch_ref` from `old` to `new`; the caller has proven it a fast-forward.
fn advance(source: &Path, branch_ref: &str, old: &str, new: &str) -> Option<RefGuard> {
    cas(source, branch_ref, new, old).then(|| RefGuard {
        source: source.to_path_buf(),
        branch_ref: branch_ref.to_string(),
        old: old.to_string(),
        new: new.to_string(),
        armed: true,
    })
}

fn relation_of(source: &Path, local: &str, origin: &str) -> Option<BranchRelation> {
    let state = match is_ancestor(source, local, origin) {
        _ if local == origin => return None,
        Some(true) => "local_behind",
        Some(false) => match is_ancestor(source, origin, local) {
            Some(true) => "local_ahead",
            Some(false) => "diverged",
            None => "unknown",
        },
        None => "unknown",
    };
    Some(BranchRelation {
        state,
        local_sha: local.to_string(),
        origin_sha: origin.to_string(),
    })
}

/// Fast-forward the local branch to `origin/<branch>`, or say why not.
fn follow_origin(source: &Path, branch_ref: &str, remote_ref: &str) -> BranchSync {
    let mut sync = BranchSync::default();
    let (Some(local), Some(origin)) =
        (rev_parse(source, branch_ref), rev_parse(source, remote_ref))
    else {
        return sync;
    };
    sync.relation = relation_of(source, &local, &origin);
    if sync
        .relation
        .as_ref()
        .is_some_and(|r| r.state == "local_behind")
    {
        sync.guard = advance(source, branch_ref, &local, &origin);
        sync.relation = match sync.guard {
            Some(_) => None,
            // Someone else moved the ref: report what is there now.
            None => {
                rev_parse(source, branch_ref).and_then(|now| relation_of(source, &now, &origin))
            }
        };
    }
    sync
}

/// The branch-exists half of provisioning. `remote` / `from_ref_branch` are the
/// BASE ref's resolved remote; the working branch itself always lives on `origin`.
pub(super) fn refresh_existing(
    source: &Path,
    branch: &str,
    from_ref: &str,
    remote: &str,
    from_ref_branch: Option<&str>,
) -> BranchProvision {
    let branch_ref = format!("refs/heads/{branch}");
    // #869: the local ref may be stale from a prior dispatch cycle
    // (r0 push → reviewer bind → r1 push observed this 3× across
    // PR-B/PR-C/etc; local ref pinned at the r0 SHA, downstream
    // `worktree::create` then lands the bound worktree at that
    // stale SHA instead of the remote PR HEAD).
    //
    // Refresh `origin/<branch>` and fast-forward the local ref BEFORE the
    // lease so `worktree::create` reads the current ref. Fast-forward ONLY:
    // a local branch that is ahead or has diverged holds unpushed work.
    //
    // Best-effort: a `fetch` failure (network outage / fake-remote fixture)
    // leaves `origin/<branch>` at its prior value and the same rules apply to
    // whatever is there.
    // #2047 scope fix: the WORKING branch lives on the push remote
    // (`origin`), independent of `from_ref`'s base remote — keep origin here.
    let fetch_out = crate::git_helpers::git_bypass_timeout(
        source,
        &["fetch", "origin", branch, "--quiet"],
        DISPATCH_FETCH_TIMEOUT,
    );
    let fetched_ok = matches!(&fetch_out, Ok(o) if o.status.success());
    let remote_ref = format!("refs/remotes/origin/{branch}");
    // #3546 R1 blocker 2: which fetch proves this branch's base is fresh
    // depends on WHERE the base comes from, so the flag is decided per arm.
    let base_from_stale_view;
    let sync;
    if rev_parse(source, &remote_ref).is_some() {
        // Base = `origin/<branch>`, refreshed by the #869 fetch above, so
        // that fetch's result is exactly the right evidence here.
        base_from_stale_view = !fetched_ok;
        sync = follow_origin(source, &branch_ref, &remote_ref);
    } else {
        // #2107 (cheerc production repro): origin/<branch> is absent, so the
        // #869 fast-forward above can't apply and `from_ref` was previously
        // DEAD CODE on the branch-exists path — an existing branch stayed on
        // its stale creation base even when the caller asked for a different
        // `from_ref` (`repo checkout from_ref=origin/dev` landed on
        // origin/main). Re-align the local ref to `from_ref`.
        //
        // FAST-FORWARD-ONLY (the load-bearing safety decision): a divergent
        // branch with unpushed work — e.g. an in-flight dispatch branch
        // combined with the default `from_ref=origin/main` — is left untouched.
        // A hard rebase would need explicit force semantics and is out of scope.
        //
        // Refresh from_ref's remote ref first (mirrors the #1755 pre-create
        // fetch) so the re-align lands on the current base, not a stale local
        // copy. All steps best-effort; the returned `fetched_ok` stays the
        // #869 working-branch fetch result (this from_ref fetch is internal).
        // #3546: this is the fetch that refreshes the base actually used on
        // this arm, so its result — not the #869 one — is what the staleness
        // flag must be read from.
        // `true` when there is no remote branch to refresh (`from_ref` is a
        // raw SHA): a literal commit cannot be a stale view of anything.
        let mut from_ref_refreshed = true;
        if let Some(rb) = from_ref_branch {
            let out = crate::git_helpers::git_bypass_timeout(
                source,
                &["fetch", remote, rb, "--quiet"],
                DISPATCH_FETCH_TIMEOUT,
            );
            from_ref_refreshed = matches!(&out, Ok(o) if o.status.success());
        }
        let mut guard = None;
        let mut based_on_from_ref = false;
        if let (Some(local), Some(base)) =
            (rev_parse(source, &branch_ref), rev_parse(source, from_ref))
        {
            if is_ancestor(source, &local, &base) == Some(true) {
                guard = (local != base)
                    .then(|| advance(source, &branch_ref, &local, &base))
                    .flatten();
                based_on_from_ref = local == base || guard.is_some();
            }
        }
        sync = BranchSync {
            guard,
            relation: None,
        };
        // Claim staleness ONLY when the branch sits on a base taken from a ref
        // this call could not refresh. Otherwise the branch keeps the tip it
        // already had — this call chose no base, so it asserts nothing.
        //
        // This is the arm that produced the reviewer's P1 false positive: a
        // branch that was never pushed makes `git fetch origin <branch>`
        // fail no matter how reachable origin is, and the old
        // `base_from_stale_view: !fetched_ok` turned that into a permanent
        // "your base is stale" for every unpushed branch.
        base_from_stale_view = based_on_from_ref && !from_ref_refreshed;
    }
    BranchProvision {
        created: false,
        // Unchanged: the pre-#3546 second tuple element is still the #869
        // working-branch fetch result.
        fetch_attempted: fetched_ok,
        base_from_stale_view,
        sync,
    }
}
