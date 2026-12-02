//! 兩個 repo 各有一個同名 branch 的 binding：一邊的 task 完成或 PR merge，
//! 不得波及另一邊。全部走 production 真實入口（`task action=done`、
//! report auto-close、pr_state scanner），再由真實 sweeper 處理 queue。

use super::*;
use std::path::PathBuf;

const BRANCH: &str = "feat/shared";

/// (agent, repo slug, task id)
type Side = (&'static str, &'static str, &'static str);
const A: Side = ("dev-a", "owner/repo-a", "t-a");
const B: Side = ("dev-b", "owner/repo-b", "t-b");

fn seed_task_opt_branch(home: &Path, id: &str, owner: &str, branch: Option<&str>) {
    use crate::task_events::{append, InstanceName, TaskEvent, TaskId};
    append(
        home,
        &InstanceName::from("test:lead"),
        TaskEvent::Created {
            task_id: TaskId(id.into()),
            title: "t".into(),
            description: String::new(),
            priority: "normal".into(),
            owner: Some(InstanceName::from(owner)),
            due_at: None,
            depends_on: Vec::new(),
            routed_to: None,
            branch: branch.map(String::from),
            bind: None,
            eta_secs: None,
            tags: vec![],
            parent_id: None,
            governing_decision_id: None,
            review_class: None,
        },
    )
    .unwrap();
}

/// 在獨立的 source repo 上租一個 managed worktree，並寫入 dispatch binding。
fn lease_side(home: &Path, side: Side, task_branch: Option<&str>) -> PathBuf {
    let (agent, slug, task_id) = side;
    let repo = itest_source_repo_at(&home.join(format!("source-{agent}")), slug);
    let lease = crate::worktree_pool::lease(home, &repo, agent, BRANCH).expect("lease");
    crate::binding::bind_full(home, agent, task_id, BRANCH, &lease.path, &repo, false)
        .expect("bind_full");
    seed_task_opt_branch(home, task_id, agent, task_branch);
    lease.path
}

fn queued_intents(home: &Path) -> Vec<AutoReleaseIntent> {
    let Ok(entries) = std::fs::read_dir(queue_dir(home)) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|e| serde_json::from_str(&std::fs::read_to_string(e.path()).unwrap()).unwrap())
        .collect()
}

/// 事故重現的共用骨架：`finisher` 的 task 完成；`bystander` 在另一個 repo
/// 持有同名 branch、task 未完成且沒有 structured branch、worktree 有 WIP。
fn assert_only_finisher_is_targeted(
    tag: &str,
    finisher: Side,
    bystander: Side,
    done: fn(&Path, Side),
) {
    let home = tmp_home(tag);
    lease_side(&home, finisher, Some(BRANCH));
    let bystander_wt = lease_side(&home, bystander, None);
    let wip = bystander_wt.join("wip.txt");
    std::fs::write(&wip, "uncommitted").unwrap();
    // 「gh 查過、沒有 PR」→ 舊碼會判定 bystander 的 lease 可放，且不需真的呼叫 gh。
    // finisher 也 seed 同樣的狀態，sweeper 處理它的 intent 時才不會去問 gh。
    for side in [finisher, bystander] {
        write_pr_slug(&home, side.1, BRANCH, MergeState::NotReady, 0, true);
    }

    done(&home, finisher);

    let targets: Vec<(String, String)> = queued_intents(&home)
        .into_iter()
        .map(|i| (i.task_id, i.lease.expect("CAS lease").agent))
        .collect();
    drain_queue(&home);
    assert!(
        bound(&home, bystander.0),
        "{} 的 binding 不得因 {} 的 task 完成而被 release",
        bystander.0,
        finisher.0
    );
    assert!(wip.exists(), "bystander 的未 commit 改動必須留在原地");
    assert!(
        !bound(&home, finisher.0),
        "control: 完成者自己的 lease 仍須照常 release"
    );
    assert_eq!(
        targets,
        vec![(finisher.2.to_string(), finisher.0.to_string())],
        "只能對完成 task 的那一個 lease 排入 release intent"
    );
    let _ = std::fs::remove_dir_all(&home);
}

fn done_via_task_handler(home: &Path, side: Side) {
    task_done_via_handler(home, side.2);
}

fn done_via_report_auto_close(home: &Path, side: Side) {
    // report auto-close 對帶 branch 的 task 需要 completion proof；
    // 走 validated-review 入口，對應 production 的 verdict auto-close。
    let closed =
        crate::tasks::auto_close::auto_close_on_validated_review(home, side.2, side.0, "VERIFIED")
            .expect("auto-close");
    assert!(closed, "precondition: report 必須關掉 task");
}

// binding 掃描順序取決於 `read_dir`（依檔案系統而異），所以兩個方向都測。

#[test]
fn task_done_in_repo_a_leaves_repo_b_lease() {
    assert_only_finisher_is_targeted("xrepo-done-a", A, B, done_via_task_handler);
}

#[test]
fn task_done_in_repo_b_leaves_repo_a_lease() {
    assert_only_finisher_is_targeted("xrepo-done-b", B, A, done_via_task_handler);
}

#[test]
fn report_auto_close_in_repo_a_leaves_repo_b_lease() {
    assert_only_finisher_is_targeted("xrepo-report-a", A, B, done_via_report_auto_close);
}

#[test]
fn report_auto_close_in_repo_b_leaves_repo_a_lease() {
    assert_only_finisher_is_targeted("xrepo-report-b", B, A, done_via_report_auto_close);
}

/// repo-a 的 PR merge 不得把 repo-b 上同名 structured branch 的 task 關掉。
#[test]
fn merge_in_repo_a_does_not_close_repo_b_task() {
    let home = tmp_home("xrepo-merge");
    lease_side(&home, A, Some(BRANCH));
    lease_side(&home, B, Some(BRANCH));
    write_pr_slug(
        &home,
        A.1,
        BRANCH,
        MergeState::Merged {
            merge_commit: "c0ffee".into(),
            merged_at: "2026-06-05T00:00:00Z".into(),
        },
        5,
        true,
    );
    let registry: crate::agent::AgentRegistry =
        std::sync::Arc::new(parking_lot::Mutex::new(std::collections::HashMap::new()));
    let poller = crate::daemon::pr_state::gh_poll::tests::MockGhPoller::new(vec![Ok(vec![])]);

    crate::daemon::pr_state::scan_and_emit_with(&home, &registry, &poller);
    drain_queue(&home);

    let status = |id: &str| {
        crate::tasks::load_routed(&home, id)
            .expect("task")
            .record()
            .status
    };
    assert!(
        status(A.2).is_terminal(),
        "control: repo-a 的 task 仍須隨 merge 關閉"
    );
    assert!(
        !status(B.2).is_terminal(),
        "repo-b 的 task 不得被 repo-a 的 merge 關閉"
    );
    assert!(bound(&home, B.0), "repo-b 的 binding 必須保留");
    let _ = std::fs::remove_dir_all(&home);
}
