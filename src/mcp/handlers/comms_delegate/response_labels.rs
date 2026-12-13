//! Fields the bind step adds to a `send kind=task` response.

use super::is_ok_result;
use crate::mcp::handlers::dispatch_hook::CiWatchOutcome;
use serde_json::{json, Value};

pub(super) fn ci_watch(result: &mut Value, watch: &CiWatchOutcome) {
    let degraded = !watch.armed && is_ok_result(result);
    if let Some(obj) = result.as_object_mut() {
        obj.insert(
            "ci_watch".into(),
            json!({
                "armed": watch.armed,
                "next_after_ci": watch.next_after_ci,
            }),
        );
        if degraded {
            obj.insert("degraded".into(), json!(true));
            obj.insert(
                "warning".into(),
                json!({
                    "code": "ci_watch_arm_failed",
                    "remediation": "CI watch could not be armed for this dispatch; \
                    run `ci action=watch` manually to enable CI-ready notifications",
                }),
            );
        }
    }
}
