//! -938：owner 已 unbound 時，`auto_close_merged_tasks` 不能靠 binding 判斷 task 屬於哪個
//! repo；dispatch 時寫入 task 的 repo（metadata `repo`，canonical `owner/repo` slug）才是
//! 持久證據。只有 repo 已記錄且 ≠ merge repo 才跳過；沒有記錄（舊資料）維持照關（#2037）。

use super::*;
use crate::task_events::{append, InstanceName, TaskEvent, TaskId};

const BRANCH: &str = "feat/shared";

fn tmp_home(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "agend-autoclose-repo-{tag}-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// 一張 owner 已 unbound（沒有 binding）、branch 已連結的 active task；
/// `repo` 為 Some 時，以 dispatch 寫入點相同的 metadata key 記錄 repo。
fn seed_unbound_task(home: &Path, id: &str, repo: Option<&str>) {
    append(
        home,
        &InstanceName::from("test:lead"),
        TaskEvent::Created {
            task_id: TaskId(id.into()),
            title: "t".into(),
            description: "work".into(),
            priority: "normal".into(),
            owner: Some(InstanceName::from("gone-agent")),
            due_at: None,
            depends_on: Vec::new(),
            routed_to: None,
            branch: None,
            bind: None,
            eta_secs: None,
            tags: vec![],
            parent_id: None,
            governing_decision_id: None,
            review_class: None,
        },
    )
    .unwrap();
    crate::tasks::link_branch_to_task(home, id, BRANCH).expect("link branch");
    if let Some(repo) = repo {
        append(
            home,
            &InstanceName::from("system:branch-link"),
            TaskEvent::MetadataSet {
                task_id: TaskId(id.into()),
                by: InstanceName::from("system:branch-link"),
                key: "repo".into(),
                value: serde_json::json!(repo),
            },
        )
        .unwrap();
    }
}

fn status_of(home: &Path, id: &str) -> TaskStatus {
    crate::tasks::list_all(home)
        .into_iter()
        .find(|t| t.id == id)
        .expect("task present")
        .status
}

#[test]
fn unbound_task_recorded_in_other_repo_is_not_closed_by_foreign_merge_938() {
    let home = tmp_home("other");
    seed_unbound_task(&home, "t-other", Some("owner/repo-b"));
    auto_close_merged_tasks(&home, "owner/repo-a", BRANCH);
    assert_ne!(
        status_of(&home, "t-other"),
        TaskStatus::Done,
        "task 記錄屬於 repo-b，repo-a 的 merge 不得關閉它（即使 owner 已 unbound）"
    );
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn unbound_task_recorded_in_same_repo_is_closed_938() {
    let home = tmp_home("same");
    seed_unbound_task(&home, "t-same", Some("owner/repo-a"));
    auto_close_merged_tasks(&home, "owner/repo-a", BRANCH);
    assert_eq!(
        status_of(&home, "t-same"),
        TaskStatus::Done,
        "同 repo 的 merge 必須照常關閉"
    );
    // slug 大小寫不同仍視為同一個 repo（與 is_bound_to_other_repo 相同的比較）。
    let home2 = tmp_home("same-case");
    seed_unbound_task(&home2, "t-case", Some("Owner/Repo-A"));
    auto_close_merged_tasks(&home2, "owner/repo-a", BRANCH);
    assert_eq!(status_of(&home2, "t-case"), TaskStatus::Done);
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&home2);
}

/// 舊資料（沒有 repo 記錄）：維持照關，避免 #2037 zombie task 回歸。
#[test]
fn unbound_task_without_recorded_repo_still_closes_legacy_938() {
    let home = tmp_home("legacy");
    seed_unbound_task(&home, "t-legacy", None);
    auto_close_merged_tasks(&home, "owner/repo-a", BRANCH);
    assert_eq!(
        status_of(&home, "t-legacy"),
        TaskStatus::Done,
        "沒有 repo 記錄的舊 task 行為不變：照關"
    );
    let _ = std::fs::remove_dir_all(&home);
}

// ── 寫入點：dispatch 與 record_task_repo ─────────────────────────────────────

fn repo_of(home: &Path, id: &str) -> Option<String> {
    crate::tasks::list_all(home)
        .into_iter()
        .find(|t| t.id == id)
        .and_then(|t| crate::tasks::task_repo(&t).map(String::from))
}

#[test]
fn record_task_repo_is_idempotent_and_never_writes_empty_938() {
    let home = tmp_home("record");
    seed_unbound_task(&home, "t-rec", None);
    assert_eq!(
        repo_of(&home, "t-rec"),
        None,
        "precondition: 沒有 repo 記錄"
    );

    assert!(
        !crate::tasks::record_task_repo(&home, "t-rec", "").unwrap(),
        "解析不到 slug（空字串）不得寫入"
    );
    assert_eq!(repo_of(&home, "t-rec"), None);

    assert!(crate::tasks::record_task_repo(&home, "t-rec", "owner/repo-a").unwrap());
    assert_eq!(repo_of(&home, "t-rec").as_deref(), Some("owner/repo-a"));
    assert!(
        !crate::tasks::record_task_repo(&home, "t-rec", "owner/repo-a").unwrap(),
        "同值重複記錄是 no-op"
    );
    assert!(
        !crate::tasks::record_task_repo(&home, "t-missing", "owner/repo-a").unwrap(),
        "不存在的 task 不寫入"
    );
    let _ = std::fs::remove_dir_all(&home);
}

/// 真實 dispatch 入口（`track_dispatch`，`handle_send` 呼叫的那支）：帶 `branch=` 的
/// task dispatch 要把 target 的 binding repo 以 canonical slug 記進 task；
/// 之後即使 owner unbound，他 repo 的 merge 也不會關掉它。
#[test]
fn dispatch_records_repo_slug_and_survives_owner_unbind_938() {
    let home = tmp_home("dispatch");
    let src = home.join("source-dev");
    std::fs::create_dir_all(&src).unwrap();
    for args in [
        vec!["init", "-q", "-b", "main"],
        vec![
            "remote",
            "add",
            "origin",
            "https://github.com/owner/repo-a.git",
        ],
    ] {
        std::process::Command::new("git")
            .args(&args)
            .current_dir(&src)
            .env("AGEND_GIT_BYPASS", "1")
            .output()
            .unwrap();
    }
    let wt = home.join("wt-dev");
    std::fs::create_dir_all(&wt).unwrap();
    crate::binding::bind_full(&home, "dev", "t-disp", BRANCH, &wt, &src, false).unwrap();
    // task 一開始沒有 branch（與生產上 `task create` 後再 dispatch 相同）。
    seed_unbound_task_without_branch(&home, "t-disp", "dev");

    let msg = crate::inbox::InboxMessage {
        from: "lead".into(),
        text: "do it".into(),
        kind: Some("task".into()),
        task_id: Some("t-disp".into()),
        timestamp: "2026-12-02T00:00:00Z".into(),
        ..Default::default()
    };
    let params = serde_json::json!({
        "from": "lead", "target": "dev", "kind": "task",
        "task_id": "t-disp", "branch": BRANCH,
    });
    crate::api::handlers::messaging::track_dispatch(&home, &params, "lead", "dev", &msg);

    assert_eq!(
        repo_of(&home, "t-disp").as_deref(),
        Some("owner/repo-a"),
        "dispatch 必須記錄 target binding 的 canonical repo slug"
    );
    // owner 之後 unbound：他 repo 的 merge 仍不得關掉這張單。
    crate::binding::unbind(&home, "dev");
    auto_close_merged_tasks(&home, "owner/repo-b", BRANCH);
    assert_ne!(status_of(&home, "t-disp"), TaskStatus::Done);
    auto_close_merged_tasks(&home, "owner/repo-a", BRANCH);
    assert_eq!(status_of(&home, "t-disp"), TaskStatus::Done);
    let _ = std::fs::remove_dir_all(&home);
}

fn seed_unbound_task_without_branch(home: &Path, id: &str, owner: &str) {
    append(
        home,
        &InstanceName::from("test:lead"),
        TaskEvent::Created {
            task_id: TaskId(id.into()),
            title: "t".into(),
            description: "work".into(),
            priority: "normal".into(),
            owner: Some(InstanceName::from(owner)),
            due_at: None,
            depends_on: Vec::new(),
            routed_to: None,
            branch: None,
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

// ── -939：merge repo 解析不到（空字串）時不得退回只比 branch 的 close ───────────────

fn bind_in_repo(home: &Path, agent: &str, slug: &str) {
    let src = home.join(format!("src-{agent}"));
    std::fs::create_dir_all(&src).unwrap();
    for args in [
        vec!["init", "-q", "-b", "main"],
        vec![
            "remote",
            "add",
            "origin",
            &format!("https://github.com/{slug}.git"),
        ],
    ] {
        std::process::Command::new("git")
            .args(&args)
            .current_dir(&src)
            .env("AGEND_GIT_BYPASS", "1")
            .output()
            .unwrap();
    }
    let wt = home.join(format!("wt-{agent}"));
    std::fs::create_dir_all(&wt).unwrap();
    crate::binding::bind_full(home, agent, "t-b", BRANCH, &wt, &src, false).unwrap();
}

/// 兩張 task 的 repo 記錄顯示同名 branch 存在於 ≥2 個 repo；merge repo 不明 → 都不關，
/// 並在 task 上留下可觀測的診斷。
#[test]
fn unknown_merge_repo_with_branch_in_two_repos_skips_and_leaves_diagnostic_939() {
    let home = tmp_home("939-ambig");
    seed_unbound_task(&home, "t-x", Some("owner/repo-a"));
    seed_unbound_task(&home, "t-y", Some("owner/repo-b"));

    auto_close_merged_tasks(&home, "", BRANCH);

    for id in ["t-x", "t-y"] {
        assert_ne!(
            status_of(&home, id),
            TaskStatus::Done,
            "{id}: repo 不明且同名 branch 跨 repo → 不得只憑 branch 關閉"
        );
        let diag = crate::tasks::list_all(&home)
            .into_iter()
            .find(|t| t.id == id)
            .and_then(|t| t.metadata.get("auto_close_skipped").cloned())
            .unwrap_or_default();
        let diag = diag.as_str().unwrap_or_default();
        assert!(
            diag.contains(BRANCH) && diag.contains("owner/repo-a") && diag.contains("owner/repo-b"),
            "{id}: 必須留下含 branch 與涉及 repo 的診斷，實際：{diag:?}"
        );
    }
    let _ = std::fs::remove_dir_all(&home);
}

/// 歧義證據來自 binding（他 repo 的 agent 仍持有同名 branch）也算。
#[test]
fn unknown_merge_repo_with_cross_repo_bindings_skips_939() {
    let home = tmp_home("939-binding");
    seed_unbound_task(&home, "t-bind", None);
    bind_in_repo(&home, "dev-a", "owner/repo-a");
    bind_in_repo(&home, "dev-b", "owner/repo-b");

    auto_close_merged_tasks(&home, "", BRANCH);

    assert_ne!(
        status_of(&home, "t-bind"),
        TaskStatus::Done,
        "binding 顯示同名 branch 在兩個 repo → 歧義，不得關閉"
    );
    let _ = std::fs::remove_dir_all(&home);
}

/// 無歧義：沒有任何 repo 證據、或所有證據只指向同一個 repo → 照舊關閉，
/// 合法的 close 不會因為 repo 不明而永遠不發生。
#[test]
fn unknown_merge_repo_without_ambiguity_still_closes_939() {
    let home = tmp_home("939-none");
    seed_unbound_task(&home, "t-none", None);
    auto_close_merged_tasks(&home, "", BRANCH);
    assert_eq!(status_of(&home, "t-none"), TaskStatus::Done);

    let home2 = tmp_home("939-one");
    seed_unbound_task(&home2, "t-one", Some("owner/repo-a"));
    bind_in_repo(&home2, "dev-a", "owner/repo-a");
    auto_close_merged_tasks(&home2, "", BRANCH);
    assert_eq!(
        status_of(&home2, "t-one"),
        TaskStatus::Done,
        "證據只指向單一 repo → 無歧義，照關"
    );
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&home2);
}

/// -938（review P2）：重新 dispatch 到解析不到 repo 的 source 時，舊的 repo 記錄不得
/// 當成新鮮證據；應失效回到「未知」，owner unbound 後同名 branch 的 merge 照關。
#[test]
fn redispatch_with_unresolvable_repo_invalidates_stale_record_938() {
    let home = tmp_home("redispatch");
    let src_a = home.join("source-a");
    std::fs::create_dir_all(&src_a).unwrap();
    for args in [
        vec!["init", "-q", "-b", "main"],
        vec![
            "remote",
            "add",
            "origin",
            "https://github.com/owner/repo-a.git",
        ],
    ] {
        std::process::Command::new("git")
            .args(&args)
            .current_dir(&src_a)
            .env("AGEND_GIT_BYPASS", "1")
            .output()
            .unwrap();
    }
    let src_b = home.join("source-b"); // 沒有 origin → 解析不到 slug
    std::fs::create_dir_all(&src_b).unwrap();
    std::process::Command::new("git")
        .args(["init", "-q", "-b", "main"])
        .current_dir(&src_b)
        .env("AGEND_GIT_BYPASS", "1")
        .output()
        .unwrap();
    let wt = home.join("wt");
    std::fs::create_dir_all(&wt).unwrap();
    seed_unbound_task_without_branch(&home, "t-re", "dev");
    let msg = crate::inbox::InboxMessage {
        from: "lead".into(),
        text: "do it".into(),
        kind: Some("task".into()),
        task_id: Some("t-re".into()),
        timestamp: "2026-12-02T00:00:00Z".into(),
        ..Default::default()
    };
    let params = serde_json::json!({
        "from": "lead", "target": "dev", "kind": "task",
        "task_id": "t-re", "branch": BRANCH,
    });

    crate::binding::bind_full(&home, "dev", "t-re", BRANCH, &wt, &src_a, false).unwrap();
    crate::api::handlers::messaging::track_dispatch(&home, &params, "lead", "dev", &msg);
    assert_eq!(repo_of(&home, "t-re").as_deref(), Some("owner/repo-a"));

    // 同 task / branch / owner 重新 dispatch 到另一個 source（origin 暫時不存在）。
    crate::binding::unbind(&home, "dev");
    crate::binding::bind_full(&home, "dev", "t-re", BRANCH, &wt, &src_b, false).unwrap();
    crate::api::handlers::messaging::track_dispatch(&home, &params, "lead", "dev", &msg);
    assert_eq!(
        repo_of(&home, "t-re"),
        None,
        "新 dispatch 的 repo 解析不到：舊 repo 記錄必須失效，不能當新鮮證據"
    );

    crate::binding::unbind(&home, "dev");
    auto_close_merged_tasks(&home, "owner/repo-b", BRANCH);
    assert_eq!(
        status_of(&home, "t-re"),
        TaskStatus::Done,
        "repo 未知 → 依計畫 A 照關"
    );
    let _ = std::fs::remove_dir_all(&home);
}

// ── review r1：query 不得改寫 task 的 repo 記錄 ─────────────────────────────

/// 走真實 SEND 入口（`handle_send`）送一則 query，correlation_id 指向既有 task。
fn send_query_about(home: &Path, task_id: &str, target: &str) {
    let mut fleet = crate::fleet::FleetConfig::default();
    for name in [target, "asker"] {
        fleet.instances.insert(
            name.into(),
            crate::fleet::InstanceConfig {
                id: Some(crate::types::InstanceId::new().full()),
                ..Default::default()
            },
        );
    }
    std::fs::write(
        crate::fleet::fleet_yaml_path(home),
        serde_yaml_ng::to_string(&fleet).unwrap(),
    )
    .unwrap();
    crate::fleet::invalidate_cache();
    let registry = Default::default();
    let configs = Default::default();
    let externals = Default::default();
    let ctx = crate::api::handlers::HandlerCtx {
        registry: &registry,
        configs: &configs,
        externals: &externals,
        notifier: None,
        home,
        capability: crate::api::RestartCapability::Unsupported,
        app_restart: None,
        post_flush: crate::api::app_restart::PostFlushSlot::new(),
        shutdown: None,
    };
    let params = serde_json::json!({
        "from": "asker", "target": target, "kind": "query", "text": "question",
        "correlation_id": task_id, "branch": BRANCH,
    });
    let result = crate::api::handlers::messaging::handle_send(&params, &ctx);
    assert_eq!(
        result["ok"],
        serde_json::json!(true),
        "real send failed: {result}"
    );
}

/// (1) query 給沒有 binding 的收件人：不得把 task 已記錄的 repo 清掉。
#[test]
fn query_to_unbound_recipient_does_not_clear_task_repo_938() {
    let home = tmp_home("r1-unbound");
    seed_unbound_task(&home, "t-query", Some("owner/repo-b"));
    send_query_about(&home, "t-query", "lead");
    assert_eq!(
        repo_of(&home, "t-query").as_deref(),
        Some("owner/repo-b"),
        "query 不是派工，不得動 task 的 repo 記錄"
    );
    auto_close_merged_tasks(&home, "owner/repo-a", BRANCH);
    assert_eq!(
        status_of(&home, "t-query"),
        TaskStatus::Open,
        "他 repo 的 merge 不得關閉 repo-b 的 task"
    );
    let _ = std::fs::remove_dir_all(&home);
}

/// (2) query 給綁在別的 repo 的收件人：不得把 task 的 repo 改寫成收件人的 repo。
#[test]
fn query_to_recipient_bound_elsewhere_does_not_rewrite_task_repo_938() {
    let home = tmp_home("r1-rebound");
    seed_unbound_task(&home, "t-query", Some("owner/repo-b"));
    bind_in_repo(&home, "lead", "owner/repo-a");
    send_query_about(&home, "t-query", "lead");
    assert_eq!(
        repo_of(&home, "t-query").as_deref(),
        Some("owner/repo-b"),
        "query 不得把 task 的 repo 改寫成收件人 binding 的 repo"
    );
    let _ = std::fs::remove_dir_all(&home);
}
