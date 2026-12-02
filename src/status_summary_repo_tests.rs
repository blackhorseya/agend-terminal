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
