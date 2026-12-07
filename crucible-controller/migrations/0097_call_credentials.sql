-- 0097_call_credentials.sql — the hub-consumed kinds a call target names in place of the
-- controller's own GitLab token or Tekton kubeconfig (ADR-0082), and the call projection a
-- binding of one carries: it reaches the hub for that call target, never the run.
ALTER TABLE secrets DROP CONSTRAINT secrets_kind_check;
ALTER TABLE secrets ADD CONSTRAINT secrets_kind_check
    CHECK (kind IN ('opaque', 'file', 'registry_authfile', 'kubeconfig', 'inference_api_key',
                    'github_token', 'gitlab_token', 'tekton_kubeconfig'));
ALTER TABLE secret_bindings DROP CONSTRAINT secret_bindings_projection_kind_check;
ALTER TABLE secret_bindings ADD CONSTRAINT secret_bindings_projection_kind_check
    CHECK (projection_kind IN ('env', 'file', 'call'));
