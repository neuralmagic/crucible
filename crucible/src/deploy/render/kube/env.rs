use crate::deploy::buildit_cache;
use crate::deploy::render::kube::{
    AWS_TOKEN_DIR, AWS_TOKEN_PATH, FORGE_STORAGE_ROOT, KUBE_API_DIR, KUBECONFIG_DIR,
    KUBECONFIG_PATH, PULL_AUTHFILE_PATH, PUSH_AUTHFILE_DIR, PUSH_AUTHFILE_PATH, Renderer,
    driver_image_env, kubernetes_sandbox_env, secret_env_vars,
};
use crate::deploy::render::pod::{downward, env_var};
use crate::openshell::gateway::{AWS_SANDBOX_ROLE_ENV, ComputeDriver};
use anyhow::Result;
use crucible_contract::driver_env::BROKER_SANDBOX_WORKDIR;
use k8s_openapi::api::core::v1 as core;
use std::path::Path;

impl Renderer<'_> {
    /// The broker-child + gate env, projected from the manifest (the source of truth) + the profile. The
    /// engine names only what it itself consumes (`BROKER_*` it reads, forge's `FORGE_*`, the openshell
    /// backend's runtime, mount-path consts); everything domain/environment-specific flows through the
    /// profile's + `[deploy]`'s generic maps, so no domain or Vertex name is baked into the engine.
    /// The directory the loop pod mounts the SPIFFE Workload API at, when the profile says the
    /// cluster gives loop pods an SVID.
    fn engine_private(&self) -> String {
        let mut gated: Vec<(&str, Vec<&str>)> = vec![
            ("KUBECONFIG", vec![KUBE_API_DIR, KUBECONFIG_DIR]),
            ("FORGE_STORAGE_ROOT", vec![FORGE_STORAGE_ROOT]),
        ];
        if self.profile.secrets.pull_authfile.is_some() {
            gated.push(("REGISTRY_AUTH_FILE", vec![PULL_AUTHFILE_PATH]));
        }
        if self.profile.secrets.push_authfile.is_some() {
            gated.push(("FORGE_AUTHFILE", vec![PUSH_AUTHFILE_DIR]));
        }
        if self.profile.cluster.aws_role_arn.is_some()
            || self.profile.cluster.aws_sandbox_role_arn.is_some()
        {
            gated.push(("AWS_WEB_IDENTITY_TOKEN_FILE", vec![AWS_TOKEN_DIR]));
        }
        let gated: Vec<(&str, &[&str])> = gated
            .iter()
            .map(|(var, paths)| (*var, paths.as_slice()))
            .collect();
        let mut always: Vec<String> = Vec::new();
        if let Some(dir) = self.loop_spiffe_dir() {
            always.push(dir);
        }
        if buildit_cache::configured(self.profile).is_some() {
            always.push(buildit_cache::TOKEN_DIR.to_string());
        }
        let mut encoded = crate::plan::confine::Confinement::encode_private(&gated);
        for path in always {
            encoded.push(';');
            encoded.push_str(&path);
        }
        encoded
    }

    pub(in crate::deploy::render::kube) fn loop_spiffe_dir(&self) -> Option<String> {
        if !self
            .profile
            .cluster
            .loop_svid_for(self.opts.cluster.as_deref())
        {
            return None;
        }
        Path::new(self.profile.cluster.spiffe_socket())
            .parent()
            .map(|dir| dir.to_string_lossy().into_owned())
    }

    pub(in crate::deploy::render::kube) fn kueue_tls_enabled(&self) -> bool {
        let Some(kueue) = &self.profile.kueue else {
            return false;
        };
        if !kueue.tls {
            return false;
        }
        match self.opts.cluster.as_deref() {
            Some(cluster) => kueue.serves(cluster),
            None => kueue.serves(crate::deploy::profile::HUB_CLUSTER),
        }
    }

    pub(in crate::deploy::render::kube) fn env(&self) -> Result<Vec<core::EnvVar>> {
        let mut env = Vec::new();
        if self.kueue_tls_enabled() {
            env.push(core::EnvVar {
                name: crate::deploy::profile::KueueCfg::ENV_CA_CERT.to_string(),
                value: Some(crate::deploy::profile::KueueCfg::TLS_CA_CERT_PATH.to_string()),
                ..Default::default()
            });
        }
        if self
            .profile
            .cluster
            .loop_svid_for(self.opts.cluster.as_deref())
        {
            env.push(core::EnvVar {
                name: crucible_contract::task_servers::ENV_LOOP_SPIFFE_SOCKET.to_string(),
                value: Some(self.profile.cluster.spiffe_socket().to_string()),
                ..Default::default()
            });
            if let Some(kueue) = &self.profile.kueue
                && let Some(td) = kueue.tunnel_trust_domain_for(self.opts.cluster.as_deref())
            {
                env.push(core::EnvVar {
                    name: crate::openshell::kueue_tunnel::ENV_TUNNEL_TRUST_DOMAIN.to_string(),
                    value: Some(td.to_string()),
                    ..Default::default()
                });
                env.push(core::EnvVar {
                    name: crate::openshell::kueue_tunnel::ENV_TUNNEL_CLUSTER_DOMAIN.to_string(),
                    value: Some(kueue.cluster_domain.clone()),
                    ..Default::default()
                });
                let ns_csv = kueue
                    .workload_namespaces
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(",");
                env.push(core::EnvVar {
                    name: crate::openshell::kueue_tunnel::ENV_TUNNEL_NAMESPACES.to_string(),
                    value: Some(ns_csv),
                    ..Default::default()
                });
                if let Some(mode) = &kueue.expose_mode
                    && mode == "ghostunnel"
                {
                    env.push(core::EnvVar {
                        name: crate::openshell::kueue_tunnel::ENV_TUNNEL_BACKEND.to_string(),
                        value: Some("ghostunnel".to_string()),
                        ..Default::default()
                    });
                }
                if let Some(port) = kueue.tunnel_port {
                    env.push(core::EnvVar {
                        name: crate::openshell::kueue_tunnel::ENV_TUNNEL_PORT.to_string(),
                        value: Some(port.to_string()),
                        ..Default::default()
                    });
                }
            }
        }

        // Generic pod env from secrets (e.g. the backend's Vertex ADC), names are the profile's.
        env.extend(secret_env_vars(self.profile));

        // The images the compute driver pairs with every sandbox (the openshell backend's
        // contract, engine-known, not a domain name, so the engine projects them).
        env.extend(driver_image_env(self.profile)?);

        let ws_basename = Path::new(self.input.workspace_dir)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "workspace".to_string());
        env.push(env_var(
            BROKER_SANDBOX_WORKDIR,
            format!("/sandbox/{ws_basename}"),
        ));

        // In-pod buildah can't mount: no /dev/fuse for the image default (overlay+fuse-overlayfs)
        // and no privileges for kernel overlay, so builds run vfs + chroot — the same recipe as
        // forge's cluster build Jobs. Pairs with the Unconfined AppArmor profile
        // (loop_security_context); both halves are needed before a build succeeds.
        if self.builds_in_pod() {
            env.push(forge::buildah::storage_driver_env());
            env.push(forge::buildah::isolation_env());
        }

        // kubectl + forge path consts fixed by the template (the broker's hooks read these).
        env.push(env_var("KUBECONFIG", KUBECONFIG_PATH.to_string()));
        env.push(env_var(
            "FORGE_STORAGE_ROOT",
            FORGE_STORAGE_ROOT.to_string(),
        ));

        // Point every containers/image consumer at the mounted authfiles, rather than shelling out to
        // `podman login`: podman honors REGISTRY_AUTH_FILE above all other lookup paths, so the
        // gateway's inherited `podman system service` pulls a private sandbox (and a private
        // supervisor, on any registry) with whatever auth kind the file carries. Only when the
        // profile actually mounts one, an unset var falls back to podman's own lookup, whereas a
        // var pointing at an absent file is an error on the very first anonymous pull.
        if self.profile.secrets.pull_authfile.is_some() {
            env.push(env_var(
                "REGISTRY_AUTH_FILE",
                PULL_AUTHFILE_PATH.to_string(),
            ));
        }
        if self.profile.secrets.push_authfile.is_some() {
            env.push(env_var("FORGE_AUTHFILE", PUSH_AUTHFILE_PATH.to_string()));
        }

        // Per-component build/deploy targets, from [deploy] (FORGE_* + the hook's own env names).
        for d in &self.input.deploy_targets {
            for (k, v) in d.broker_env() {
                env.push(env_var(&k, v));
            }
        }

        // Publish-on-keep AWS auth (IRSA): the role + the projected sts-token path (region from profile env).
        if let Some(arn) = self.profile.cluster.aws_role_arn.as_deref()
            && !arn.is_empty()
        {
            env.push(env_var("AWS_ROLE_ARN", arn.to_string()));
            env.push(env_var(
                "AWS_WEB_IDENTITY_TOKEN_FILE",
                AWS_TOKEN_PATH.to_string(),
            ));
        }

        // Sandbox S3 reads: the gateway runs as this read-only role via the same projected token
        // and its `aws-s3` provider signs sandbox egress at the proxy (see openshell::run).
        if let Some(arn) = self.profile.cluster.aws_sandbox_role_arn.as_deref()
            && !arn.is_empty()
        {
            env.push(env_var(AWS_SANDBOX_ROLE_ENV, arn.to_string()));
        }

        env.push(env_var(
            crate::plan::confine::ENV_ENGINE_PRIVATE,
            self.engine_private(),
        ));

        // Under the kubernetes driver, project the config the runtime `gateway_toml()` reads to
        // build the `[openshell.drivers.kubernetes]` block.
        if self.driver == ComputeDriver::Kubernetes
            && let Some(sandbox_image) = self.sandbox_image.as_deref()
        {
            env.extend(kubernetes_sandbox_env(self.profile, sandbox_image)?);
        }

        // The node's IP, so a profile can address a node-local collector as "$(HOST_IP):4317".
        // MUST precede the profile's own [env] below: kubelet expands $(VAR) only against vars
        // defined earlier in the same container, and an unexpanded reference is passed through as
        // that literal string rather than failing.
        env.push(downward("HOST_IP", "status.hostIP"));

        // The pod's own identity from the downward API: name + uid + namespace let the broker set
        // this pod as its GPU Jobs' owner, so orphaned
        // jobs garbage-collect when the pod dies instead of holding a GPU for nobody. Same ordering
        // constraint as HOST_IP above, so a profile can interpolate these too.
        env.push(downward(crucible_contract::ENV_POD_NAME, "metadata.name"));
        env.push(downward("CRUCIBLE_POD_UID", "metadata.uid"));
        env.push(downward("CRUCIBLE_POD_NAMESPACE", "metadata.namespace"));

        // Stamp the pod onto every span the loop exports. One loop pod is one run, so this is the
        // key that groups a run's turns while it is still going: the run span covers the whole loop
        // and a span only reaches the backend once it ENDS, so until the run finishes there is no
        // exported ancestor to group by. A resource attribute is on each span as it arrives.
        // The SDK reads this via Resource::builder()'s EnvResourceDetector. The profile's [env]
        // below can replace it outright (duplicate names: last wins).
        env.push(env_var(
            "OTEL_RESOURCE_ATTRIBUTES",
            "k8s.pod.name=$(CRUCIBLE_POD_NAME),k8s.namespace.name=$(CRUCIBLE_POD_NAMESPACE)"
                .to_string(),
        ));

        // Run identity for anything that has to name this run to a human (today: the broker's
        // distress page). The broker inherits the loop pod's env wholesale, so naming them here is
        // the whole plumbing. Before the profile's [env] so a profile can override them.
        env.push(env_var(
            crucible_contract::ENV_RUN_NAME,
            self.input.name.to_string(),
        ));
        env.push(env_var(
            "CRUCIBLE_ITERATIONS",
            self.opts.iterations.to_string(),
        ));
        env.push(env_var("CRUCIBLE_LOOP_IMAGE", self.image.clone()));

        // Generic environment env the domain's hooks/gate need, names are the profile's. Last so
        // a profile can override a default if it ever needs to.
        for (k, v) in &self.profile.env {
            env.push(env_var(k, v.clone()));
        }

        // The controller the run uploads its evidence to, with the run token the controller's
        // Secret projects (RFC-0004:C-RUN-EVIDENCE). Absent = no controller to reach; the wrapper
        // dumps the session behind the `SESSION` delimiter instead.
        if let Some(url) = &self.profile.cluster.ingest_url {
            env.push(env_var(crucible_contract::ENV_CONTROLLER_URL, url.clone()));
        }

        Ok(env)
    }
}
