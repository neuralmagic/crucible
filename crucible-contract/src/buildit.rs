//! Names the controller, the loop, and the per-run buildit server share.

/// The URL sandboxes reach buildit at unless `[buildit] url` names another, and the audience of the
/// tokens it accepts.
pub const URL: &str = "http://host.openshell.internal:8848/mcp";

/// The port in [`URL`], which buildit listens on in the loop pod.
pub const PORT: u16 = 8848;

/// The controller's run identity when its engines share a network namespace.
pub const ENV_LOCAL_RUN_ID: &str = "CRUCIBLE_LOCAL_RUN_ID";

/// Where a loop pod mounts the shared cache's write token, when its builds may write.
pub const CACHE_TOKEN_FILE: &str = "/etc/buildit-cache/token";

pub const LABEL_MANAGED_BY: &str = "buildit.dev/managed-by";
pub const MANAGED_BY: &str = "mcp";
pub const LABEL_RUN_POD: &str = "crucible.dev/run-pod";
pub const ANNOTATION_RUN_ID: &str = "crucible.dev/run-id";

pub fn run_pod_label(run_id: &str) -> String {
    let bytes = run_id.as_bytes();
    let valid = !run_id.is_empty()
        && run_id.len() <= 63
        && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes.last().is_some_and(u8::is_ascii_alphanumeric)
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    if valid {
        return run_id.to_string();
    }
    crate::artifact::sha256_hex(bytes)[..16].to_string()
}

pub fn jobs_selector() -> String {
    format!("{LABEL_MANAGED_BY}={MANAGED_BY},{LABEL_RUN_POD}")
}

pub fn run_jobs_selector(run_id: &str) -> String {
    format!(
        "{LABEL_MANAGED_BY}={MANAGED_BY},{LABEL_RUN_POD}={}",
        run_pod_label(run_id)
    )
}

#[cfg(test)]
mod tests {
    use crate::buildit::{
        LABEL_MANAGED_BY, LABEL_RUN_POD, MANAGED_BY, run_jobs_selector, run_pod_label,
    };

    #[test]
    fn valid_run_pod_names_are_kept_verbatim_as_label_values() {
        assert_eq!(
            run_pod_label("crucible-run-brave-otter-abc12"),
            "crucible-run-brave-otter-abc12"
        );
    }

    #[test]
    fn long_or_invalid_run_ids_hash_to_sixteen_hex_chars() {
        let long = format!("playbook_{}_1234567890", "a".repeat(60));
        let hashed = run_pod_label(&long);
        assert_eq!(hashed.len(), 16);
        assert!(
            hashed
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        );
        assert_eq!(hashed, run_pod_label(&long));

        let invalid = "bad/run:id";
        let hashed_invalid = run_pod_label(invalid);
        assert_eq!(hashed_invalid.len(), 16);
        assert_ne!(hashed_invalid, hashed);
    }

    #[test]
    fn run_jobs_selector_scopes_to_managed_mcp_jobs_for_the_run() {
        assert_eq!(
            run_jobs_selector("crucible-run-1"),
            format!("{LABEL_MANAGED_BY}={MANAGED_BY},{LABEL_RUN_POD}=crucible-run-1")
        );
    }
}
