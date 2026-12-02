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

// ── PR #60 殘留（-936 / -937）──────────────────────────────────────────────

/// -936：他 repo 同名 branch 的 task 已 done，不得被當成本 repo lease 可釋放的證據。
/// bystander（repo-a）的 task 沒有 structured branch、未完成、worktree 有 WIP；
/// repo-b 的 task 完成。對 repo-a 的 lease 跑 sweeper，gh 查過無 PR（QueriedNone）。
#[test]
fn other_repo_done_task_is_not_release_evidence_936() {
    let home = tmp_home("xrepo-936-sweep");
    let bystander_wt = lease_side(&home, A, None);
    lease_side(&home, B, Some(BRANCH));
    let wip = bystander_wt.join("wip.txt");
    std::fs::write(&wip, "uncommitted").unwrap();
    for side in [A, B] {
        write_pr_slug(&home, side.1, BRANCH, MergeState::NotReady, 0, true);
    }

    task_done_via_handler(&home, B.2);
    // 只為 repo-a 的 lease 排入 recompute（模擬任何會觸發 repo-a 掃描的事件）。
    let binding_a = crate::binding::read(&home, A.0).expect("binding a");
    enqueue_release_for_lease(&home, A.0, &binding_a, "task_done");
    drain_queue(&home);

    assert!(
        bound(&home, A.0),
        "repo-b 的 task done 不得讓 repo-a 的 lease 被 release"
    );
    assert!(wip.exists(), "repo-a 的未 commit 改動必須留在原地");
    assert!(
        !bound(&home, B.0),
        "control: repo-b 自己的 lease 仍須照常 release"
    );
    let _ = std::fs::remove_dir_all(&home);
}

/// -936 直接驗證謂詞：他 repo 的 done task 不算證據；同 repo 的 done task 才算。
#[test]
fn all_branch_tasks_done_counts_only_this_repo_936() {
    let home = tmp_home("xrepo-936-pred");
    lease_side(&home, A, None); // repo-a：task 無 branch，不在 branch 比對內
    lease_side(&home, B, Some(BRANCH));
    task_done_via_handler(&home, B.2);

    assert!(
        !all_branch_tasks_done(&home, A.1, BRANCH),
        "repo-a 沒有任何屬於自己的 done task，不得判定為完成"
    );
    assert!(
        all_branch_tasks_done(&home, B.1, BRANCH),
        "control: repo-b 自己的 task 已 done，須判定為完成"
    );
    let _ = std::fs::remove_dir_all(&home);
}

/// -937：merge 事件的 branch scan 第一筆命中他 repo 時，仍須找到同 repo 的 binding。
/// `read_dir` 順序不定，所以對 repo-a、repo-b 各發一次 merge；舊碼必有一次落空。
#[test]
fn merge_recompute_finds_same_repo_binding_after_cross_repo_hit_937() {
    for target in [A, B] {
        let home = tmp_home(&format!("xrepo-937-{}", target.0));
        lease_side(&home, A, Some(BRANCH));
        lease_side(&home, B, Some(BRANCH));

        enqueue_release_recompute(&home, target.1, BRANCH, "merge");

        let agents: Vec<String> = queued_intents(&home)
            .into_iter()
            .map(|i| i.lease.expect("CAS lease").agent)
            .collect();
        assert_eq!(
            agents,
            vec![target.0.to_string()],
            "{} 的 merge 只能、且必須對 {} 的 lease 排入 release intent",
            target.1,
            target.0
        );
        let _ = std::fs::remove_dir_all(&home);
    }
}

/// -937：同 repo 同 branch 有多筆 binding（例如 implementer 與 reviewer 各自的 lease）時，
/// merge recompute 對「每一筆」同 repo lease 都排入 intent，他 repo 的仍不碰。
#[test]
fn merge_recompute_enqueues_every_same_repo_binding_937() {
    let home = tmp_home("xrepo-937-multi");
    lease_side(&home, A, Some(BRANCH));
    lease_side(&home, B, Some(BRANCH));
    // 第二個 repo-a binding（同 repo、同 branch、不同 agent / task / worktree）。
    let repo_a = home.join(format!("source-{}", A.0));
    let extra_wt = home.join("extra-wt");
    std::fs::create_dir_all(&extra_wt).unwrap();
    crate::binding::bind_full(&home, "dev-a2", "t-a2", BRANCH, &extra_wt, &repo_a, false)
        .expect("bind_full second same-repo binding");
    seed_task_opt_branch(&home, "t-a2", "dev-a2", Some(BRANCH));

    enqueue_release_recompute(&home, A.1, BRANCH, "merge");

    let mut agents: Vec<String> = queued_intents(&home)
        .into_iter()
        .map(|i| i.lease.expect("CAS lease").agent)
        .collect();
    agents.sort();
    assert_eq!(
        agents,
        vec!["dev-a".to_string(), "dev-a2".to_string()],
        "同 repo 的每筆 binding 都要排入 intent，且不含 repo-b"
    );
    let _ = std::fs::remove_dir_all(&home);
}

/// -936（review P1）：他 repo 已完成的舊 task，其 owner 之後在 repo-a 開了新 task
/// （binding 換成 repo-a、task_id 不同）。owner 的「現在」binding 不能回頭證明舊 task 屬於 repo-a。
#[test]
fn old_foreign_terminal_task_is_not_evidence_after_owner_rebinds_936() {
    let home = tmp_home("xrepo-936-rebind");
    lease_side(&home, A, None);
    lease_side(&home, B, Some(BRANCH));
    task_done_via_handler(&home, B.2);
    // dev-b 完成 repo-b 的 t-b 之後，改在 repo-a 以另一個 task 工作。
    crate::binding::unbind(&home, B.0);
    let repo_a = home.join(format!("source-{}", A.0));
    let wt = home.join("rebind-wt");
    std::fs::create_dir_all(&wt).unwrap();
    crate::binding::bind_full(&home, B.0, "t-b-new", BRANCH, &wt, &repo_a, false).unwrap();

    assert!(
        !all_branch_tasks_done(&home, A.1, BRANCH),
        "repo-b 的舊 terminal task 不得因 owner 現在綁在 repo-a 就被當成 repo-a 的完成證據"
    );
    let _ = std::fs::remove_dir_all(&home);
}

/// P1+P2 合併行為：task 先在 repo-a dispatch（記錄 repo-a），之後重新 dispatch 到解析不到
/// repo 的 source（記錄被清除），完成後 -936 必須把它當成「repo 不明」，不能再沿用舊的
/// repo-a 記錄當完成證據。
#[test]
fn redispatch_to_unresolvable_repo_makes_terminal_task_unknown_for_936() {
    let home = tmp_home("xrepo-936-redispatch");
    let repo_a = itest_source_repo_at(&home.join("source-a"), A.1);
    let src_none = home.join("source-none"); // 沒有 origin → 解析不到 slug
    std::fs::create_dir_all(&src_none).unwrap();
    std::process::Command::new("git")
        .args(["init", "-q", "-b", "main"])
        .current_dir(&src_none)
        .env("AGEND_GIT_BYPASS", "1")
        .output()
        .unwrap();
    let wt = home.join("wt");
    std::fs::create_dir_all(&wt).unwrap();
    seed_task_opt_branch(&home, "t-re", "dev-re", None);
    let msg = crate::inbox::InboxMessage {
        from: "lead".into(),
        text: "do it".into(),
        kind: Some("task".into()),
        task_id: Some("t-re".into()),
        timestamp: "2026-12-02T00:00:00Z".into(),
        ..Default::default()
    };
    let params = serde_json::json!({
        "from": "lead", "target": "dev-re", "kind": "task",
        "task_id": "t-re", "branch": BRANCH,
    });

    crate::binding::bind_full(&home, "dev-re", "t-re", BRANCH, &wt, &repo_a, false).unwrap();
    crate::api::handlers::messaging::track_dispatch(&home, &params, "lead", "dev-re", &msg);
    task_done_via_handler(&home, "t-re");
    assert!(
        all_branch_tasks_done(&home, A.1, BRANCH),
        "precondition: repo-a 的 dispatch 記錄 + 已完成 → 完成證據成立"
    );

    // 同 task 重新 dispatch 到解析不到 repo 的 source：舊記錄失效。
    crate::binding::unbind(&home, "dev-re");
    crate::binding::bind_full(&home, "dev-re", "t-re", BRANCH, &wt, &src_none, false).unwrap();
    crate::api::handlers::messaging::track_dispatch(&home, &params, "lead", "dev-re", &msg);
    assert!(
        !all_branch_tasks_done(&home, A.1, BRANCH),
        "重新 dispatch 後 repo 不明：不得再把舊記錄當成 repo-a 的完成證據"
    );
    let _ = std::fs::remove_dir_all(&home);
}
