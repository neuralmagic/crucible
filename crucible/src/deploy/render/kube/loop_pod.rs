use crate::deploy::buildit_cache;
use crate::deploy::profile::BuilditCacheCfg;
use crate::deploy::render::kube::{
    AWS_TOKEN_DIR, BUILDIT_BIN_DIR, BUILDIT_BIN_VOLUME, FORGE_STORAGE_ROOT, KUBE_API_DIR,
    KUBECONFIG_DIR, PACK_CM_VOLUME, PACK_SRC_DIR, PACK_TARBALL_KEY, PACK_WORKDIR_VOLUME,
    PULL_AUTHFILE_PATH, PUSH_AUTHFILE_DIR, RUN_INPUTS_KEY, Renderer, agent_security_context,
    resources,
};
use crate::deploy::render::pod::{ProfilePod, RestartPolicy};
use anyhow::Result;
use k8s_openapi::api::core::v1 as core;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use std::collections::BTreeMap;

/// The loop pod's volume holding the SPIFFE Workload API socket.
const LOOP_SPIFFE_VOLUME: &str = "spiffe-workload-api";
/// The SPIFFE CSI driver, which serves the Workload API socket to a pod.
const SPIFFE_CSI_DRIVER: &str = "csi.spiffe.io";

/// Where `[buildit] image` holds the binary.
const BUILDIT_IN_IMAGE: &str = "/usr/local/bin/buildit";

/// What in-pod buildah needs when seccomp/SCC is the gate, in the order buildah fails without them:
/// the user namespace and its uid_map, file capabilities on extracted layers, its RLIMIT_NOFILE
/// bump, and chroot isolation itself. Requested only under `[cluster].buildah_capabilities`.
const BUILDAH_CAPABILITIES: [&str; 7] = [
    "SYS_ADMIN",
    "SYS_RESOURCE",
    "SETFCAP",
    "SYS_CHROOT",
    "MKNOD",
    "SETUID",
    "SETGID",
];

impl Renderer<'_> {
    /// Whether the loop pod runs buildah itself (`build_epp` / codegen builds). containerd's
    /// default AppArmor profile denies mount syscalls even inside a user namespace, which kills
    /// every in-pod build (storage init, layer extraction, chroot isolation), so those pods need
    /// `appArmorProfile: Unconfined` on the loop container — the same fix forge applies to its
    /// cluster build Jobs. Scoped to building domains only: Unconfined violates baseline PSA, and
    /// plain domains should keep scheduling under restricted PSA/SCC.
    pub(in crate::deploy::render::kube) fn builds_in_pod(&self) -> bool {
        self.input
            .deploy_targets
            .iter()
            .any(|d| d.buildah.is_some())
    }

    fn loop_security_context(&self) -> Option<core::SecurityContext> {
        let mut sc = agent_security_context(self.driver);
        if self.builds_in_pod() {
            sc.get_or_insert_with(Default::default).app_armor_profile =
                Some(core::AppArmorProfile {
                    type_: "Unconfined".to_string(),
                    localhost_profile: None,
                });
        }
        // The seccomp/SCC half of the same problem (see `Cluster::buildah_capabilities`). AppArmor
        // is not the gate on OpenShift: buildah dies on `unshare`, then `uid_map`, then file caps,
        // then RLIMIT_NOFILE, each needing a capability the restricted default drops.
        if self.profile.cluster.buildah_capabilities {
            let sc = sc.get_or_insert_with(Default::default);
            sc.seccomp_profile = Some(core::SeccompProfile {
                type_: "Unconfined".to_string(),
                localhost_profile: None,
            });
            sc.capabilities = Some(core::Capabilities {
                add: Some(BUILDAH_CAPABILITIES.iter().map(|c| c.to_string()).collect()),
                drop: None,
            });
        }
        sc
    }

    /// Whether a restarted container finds this run's state and resumes from it. A claim holds it
    /// for any run. A delivered pack's domain dir is an emptyDir, which outlives the container, so
    /// a delivered playbook resumes without one; a loop does not, since its exit code reports what
    /// the run achieved and a restart on it would repeat a finished run.
    pub(in crate::deploy::render::kube) fn resumable(&self) -> bool {
        self.state_pvc().is_some() || (self.opts.playbook.is_some() && self.opts.pack.is_some())
    }

    /// The profile's run-state claim, or None when this render persists nothing.
    fn state_pvc(&self) -> Option<&crate::deploy::profile::StatePvc> {
        self.profile.cluster.state_pvc.as_ref()
    }

    /// The profile-named existing claim, or `<run>-state` when the profile carries a template.
    /// None = no persistence.
    fn state_claim_name(&self) -> Option<String> {
        match self.state_pvc()? {
            crate::deploy::profile::StatePvc::Existing(name) => Some(name.clone()),
            crate::deploy::profile::StatePvc::Template(_) => {
                Some(format!("{}-state", self.input.name))
            }
        }
    }

    /// Where inside the claim this run's state lives. A named existing claim is shared by every run
    /// pointed at it, so each run gets its own `state/<run>` subtree or two runs would interleave
    /// their session.jsonl. A template claim is already per-run, so it mounts at the root.
    fn state_sub_path(&self) -> Option<String> {
        match self.state_pvc()? {
            crate::deploy::profile::StatePvc::Existing(_) => {
                Some(format!("state/{}", self.input.name))
            }
            crate::deploy::profile::StatePvc::Template(_) => None,
        }
    }

    /// The run-state claim mounted over the domain dir's `state/`, or None when this render
    /// persists nothing.
    fn state_mount(&self) -> Option<core::VolumeMount> {
        self.state_pvc()?;
        Some(core::VolumeMount {
            name: "run-state".to_string(),
            mount_path: format!("{}/state", self.domain_dir()),
            sub_path: self.state_sub_path(),
            ..Default::default()
        })
    }

    /// Generated when `state_pvc` is a template. No ownerReferences: a static render has no owner
    /// UID to point at, and the claim outliving the pod is the point.
    pub(in crate::deploy::render::kube) fn state_pvc_doc(
        &self,
    ) -> Option<core::PersistentVolumeClaim> {
        let crate::deploy::profile::StatePvc::Template(t) = self.state_pvc()? else {
            return None;
        };
        let mut labels = BTreeMap::from([
            (
                crucible_contract::MANAGED_BY_KEY.to_string(),
                crucible_contract::MANAGED_BY_VALUE.to_string(),
            ),
            ("crucible/run".to_string(), self.input.name.to_string()),
        ]);
        labels.extend(t.labels.clone());
        Some(core::PersistentVolumeClaim {
            metadata: ObjectMeta {
                name: self.state_claim_name(),
                namespace: Some(self.profile.cluster.loop_namespace.clone()),
                labels: Some(labels),
                annotations: (!t.annotations.is_empty()).then(|| t.annotations.clone()),
                ..Default::default()
            },
            spec: Some(core::PersistentVolumeClaimSpec {
                access_modes: Some(
                    t.access_modes
                        .iter()
                        .map(|m| m.as_str().to_string())
                        .collect(),
                ),
                storage_class_name: t.storage_class.clone(),
                resources: Some(core::VolumeResourceRequirements {
                    requests: Some(BTreeMap::from([(
                        "storage".to_string(),
                        k8s_openapi::apimachinery::pkg::api::resource::Quantity(t.size.clone()),
                    )])),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        })
    }

    pub(in crate::deploy::render::kube) fn pod(&self) -> Result<core::Pod> {
        let mut script = self.wrapper_script()?;
        if self.buildit_image.is_some() {
            script.insert_str(0, &format!("export PATH=\"{BUILDIT_BIN_DIR}:$PATH\"\n"));
        }
        let container = core::Container {
            name: "loop".to_string(),
            image: Some(self.image.clone()),
            image_pull_policy: Some("IfNotPresent".to_string()),
            command: Some(vec!["/bin/sh".to_string(), "-c".to_string()]),
            args: Some(vec![script]),
            security_context: self.loop_security_context(),
            env: Some(self.env()?),
            volume_mounts: Some(self.volume_mounts()),
            resources: Some(self.resources()),
            ..Default::default()
        };

        Ok(ProfilePod {
            profile: self.profile,
            labels: BTreeMap::from([
                ("app".to_string(), "autoresearch-local".to_string()),
                ("issue".to_string(), self.input.name.to_string()),
                // The `crucible ps` selector: every rendered loop pod, regardless of domain/profile.
                (
                    crucible_contract::MANAGED_BY_KEY.to_string(),
                    crucible_contract::MANAGED_BY_VALUE.to_string(),
                ),
                ("crucible/run".to_string(), self.input.name.to_string()),
            ]),
            service_account: self.profile.cluster.service_account.clone(),
            automount_token: Some(false),
            // A resumable run lets the kubelet restart a crashed container: the wrapper finds
            // the session log and passes --resume. Otherwise a restart would start the run over
            // from nothing, so the pod stays one-shot.
            restart: Some(if self.resumable() {
                RestartPolicy::OnFailure
            } else {
                RestartPolicy::Never
            }),
            host_aliases: self.host_aliases(),
        }
        .pod(
            format!("{}-loop", self.input.name),
            self.profile.cluster.loop_namespace.clone(),
            vec![container],
            self.init_containers(),
            Some(self.volumes()),
        ))
    }

    /// The in-pod domain directory the wrapper resolves (`<domains_root>/<domain>`). For a baked domain
    /// this path already exists in the loop image (read-only rootfs content); for a PACK it is a
    /// writable emptyDir the init-container stages the ConfigMap into.
    pub(in crate::deploy::render::kube) fn domain_dir(&self) -> String {
        format!(
            "{}/{}",
            self.profile.image.domains_root.trim_end_matches('/'),
            self.domain
        )
    }

    /// The pack-staging init-container, present only under pack delivery: extract the ConfigMap's pack
    /// tarball into the writable domain-dir emptyDir so the main container reads AND writes there
    /// (`STEER.md`, `state/`, the workspace clone). It mounts the run-state claim where the main
    /// container does, so inputs under `state/` land where the run reads them. Reuses the loop
    /// image (it has `/bin/sh`, `tar`, and `gzip`), no extra pull.
    fn init_containers(&self) -> Option<Vec<core::Container>> {
        let init: Vec<core::Container> = self
            .pack_stage()
            .into_iter()
            .chain(self.buildit_bin())
            .collect();
        (!init.is_empty()).then_some(init)
    }

    /// With `[buildit] image`, the init container that copies its `buildit` into the emptyDir the
    /// loop container runs it from. An image named by tag is pulled for every pod, so a moved tag
    /// reaches every node.
    fn buildit_bin(&self) -> Option<core::Container> {
        let image = self.buildit_image.as_ref()?;
        let pull = if image.contains("@sha256:") {
            "IfNotPresent"
        } else {
            "Always"
        };
        Some(core::Container {
            name: BUILDIT_BIN_VOLUME.to_string(),
            image: Some(image.clone()),
            image_pull_policy: Some(pull.to_string()),
            command: Some(vec![
                "cp".to_string(),
                BUILDIT_IN_IMAGE.to_string(),
                format!("{BUILDIT_BIN_DIR}/buildit"),
            ]),
            volume_mounts: Some(vec![core::VolumeMount {
                name: BUILDIT_BIN_VOLUME.to_string(),
                mount_path: BUILDIT_BIN_DIR.to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        })
    }

    fn pack_stage(&self) -> Option<core::Container> {
        let pack = self.opts.pack.as_ref()?;
        let domain_dir = self.domain_dir();
        let mut script = format!(
            "set -e\nmkdir -p {domain_dir}\ntar -xzf {PACK_SRC_DIR}/{PACK_TARBALL_KEY} -C {domain_dir}\n"
        );
        if !pack.inputs.is_empty() {
            script.push_str(&format!(
                "tar -xzf {PACK_SRC_DIR}/{RUN_INPUTS_KEY} -C {domain_dir}\n"
            ));
        }
        Some(core::Container {
            name: "pack-stage".to_string(),
            image: Some(self.image.clone()),
            image_pull_policy: Some("IfNotPresent".to_string()),
            command: Some(vec!["/bin/sh".to_string(), "-c".to_string()]),
            args: Some(vec![script]),
            volume_mounts: Some(
                [
                    core::VolumeMount {
                        name: PACK_CM_VOLUME.to_string(),
                        mount_path: PACK_SRC_DIR.to_string(),
                        read_only: Some(true),
                        ..Default::default()
                    },
                    core::VolumeMount {
                        name: PACK_WORKDIR_VOLUME.to_string(),
                        mount_path: domain_dir,
                        ..Default::default()
                    },
                ]
                .into_iter()
                .chain(self.state_mount())
                .collect(),
            ),
            ..Default::default()
        })
    }

    fn volume_mounts(&self) -> Vec<core::VolumeMount> {
        let ro = |name: &str, path: &str, sub: Option<&str>| core::VolumeMount {
            name: name.to_string(),
            mount_path: path.to_string(),
            sub_path: sub.map(str::to_string),
            read_only: Some(true),
            ..Default::default()
        };
        let mut mounts = Vec::new();
        if self.profile.secrets.pull_authfile.is_some() {
            mounts.push(ro("quay-auth", PULL_AUTHFILE_PATH, Some("auth.json")));
        }
        mounts.push(ro("kube-api", KUBE_API_DIR, None));
        mounts.push(ro("kubeconfig", KUBECONFIG_DIR, None));
        if let Some(dir) = self.loop_spiffe_dir() {
            mounts.push(ro(LOOP_SPIFFE_VOLUME, &dir, None));
        }
        if self.kueue_tls_enabled() {
            mounts.push(ro(
                "kueue-ca",
                crate::deploy::profile::KueueCfg::TLS_CA_MOUNT_DIR,
                None,
            ));
        }
        if self.profile.secrets.push_authfile.is_some() {
            mounts.push(ro("quay-push", PUSH_AUTHFILE_DIR, None));
        }
        if buildit_cache::configured(self.profile).is_some() {
            mounts.push(ro("buildit-cache-token", buildit_cache::TOKEN_DIR, None));
        }
        if self.profile.cluster.aws_role_arn.is_some()
            || self.profile.cluster.aws_sandbox_role_arn.is_some()
        {
            mounts.push(ro("aws-token", AWS_TOKEN_DIR, None));
        }
        // Isolated buildah storage + pulled build context + composite ctx; emptyDir = per-run fresh.
        mounts.push(core::VolumeMount {
            name: "forge-storage".to_string(),
            mount_path: FORGE_STORAGE_ROOT.to_string(),
            ..Default::default()
        });
        if self.buildit_image.is_some() {
            mounts.push(ro(BUILDIT_BIN_VOLUME, BUILDIT_BIN_DIR, None));
        }
        // Pack delivery: the staged, writable domain dir (the init-container populated it from the CM).
        if self.opts.pack.is_some() {
            mounts.push(core::VolumeMount {
                name: PACK_WORKDIR_VOLUME.to_string(),
                mount_path: self.domain_dir(),
                ..Default::default()
            });
        }
        // Persistent run state: mounted OVER the domain dir's state/ subdir so session.jsonl and
        // the agent-session files outlive the pod (the wrapper's `--resume` reads them back).
        mounts.extend(self.state_mount());
        mounts
    }

    fn volumes(&self) -> Vec<core::Volume> {
        let mut volumes = Vec::new();

        // The registry PULL authfile, when the profile names one.
        if let Some(secret) = &self.profile.secrets.pull_authfile {
            volumes.push(core::Volume {
                name: "quay-auth".to_string(),
                secret: Some(core::SecretVolumeSource {
                    secret_name: Some(secret.clone()),
                    ..Default::default()
                }),
                ..Default::default()
            });
        }

        if self.loop_spiffe_dir().is_some() {
            volumes.push(core::Volume {
                name: LOOP_SPIFFE_VOLUME.to_string(),
                csi: Some(core::CSIVolumeSource {
                    driver: SPIFFE_CSI_DRIVER.to_string(),
                    read_only: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            });
        }
        if self.kueue_tls_enabled() {
            volumes.push(core::Volume {
                name: "kueue-ca".to_string(),
                secret: Some(core::SecretVolumeSource {
                    secret_name: Some(
                        crate::deploy::profile::KueueCfg::TLS_CA_SECRET_NAME.to_string(),
                    ),
                    items: Some(vec![core::KeyToPath {
                        key: "ca.crt".to_string(),
                        path: "ca.crt".to_string(),
                        ..Default::default()
                    }]),
                    ..Default::default()
                }),
                ..Default::default()
            });
        }

        // kubectl auth: a projected, auto-rotating SA token + the cluster CA.
        volumes.push(core::Volume {
            name: "kube-api".to_string(),
            projected: Some(core::ProjectedVolumeSource {
                sources: Some(vec![
                    core::VolumeProjection {
                        service_account_token: Some(core::ServiceAccountTokenProjection {
                            expiration_seconds: Some(3600),
                            path: "token".to_string(),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    core::VolumeProjection {
                        config_map: Some(core::ConfigMapProjection {
                            name: "kube-root-ca.crt".to_string(),
                            items: Some(vec![core::KeyToPath {
                                key: "ca.crt".to_string(),
                                path: "ca.crt".to_string(),
                                ..Default::default()
                            }]),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                ]),
                ..Default::default()
            }),
            ..Default::default()
        });

        volumes.push(core::Volume {
            name: "kubeconfig".to_string(),
            config_map: Some(core::ConfigMapVolumeSource {
                name: self.profile.cluster.kubeconfig_configmap.clone(),
                ..Default::default()
            }),
            ..Default::default()
        });

        // The registry robot PUSH cred (dockerconfigjson) surfaced as /etc/quay/push.json, when named.
        if let Some(secret) = &self.profile.secrets.push_authfile {
            volumes.push(core::Volume {
                name: "quay-push".to_string(),
                secret: Some(core::SecretVolumeSource {
                    secret_name: Some(secret.clone()),
                    items: Some(vec![core::KeyToPath {
                        key: ".dockerconfigjson".to_string(),
                        path: "push.json".to_string(),
                        ..Default::default()
                    }]),
                    ..Default::default()
                }),
                ..Default::default()
            });
        }

        if let Some((_, cache)) = buildit_cache::configured(self.profile) {
            volumes.push(core::Volume {
                name: "buildit-cache-token".to_string(),
                secret: Some(core::SecretVolumeSource {
                    secret_name: Some(cache.token_secret.to_string()),
                    items: Some(vec![core::KeyToPath {
                        key: BuilditCacheCfg::TOKEN_KEY.to_string(),
                        path: BuilditCacheCfg::TOKEN_KEY.to_string(),
                        ..Default::default()
                    }]),
                    optional: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            });
        }

        // Projected SA token audience'd to AWS STS (the role trust requires aud=sts.amazonaws.com).
        if self.profile.cluster.aws_role_arn.is_some()
            || self.profile.cluster.aws_sandbox_role_arn.is_some()
        {
            volumes.push(core::Volume {
                name: "aws-token".to_string(),
                projected: Some(core::ProjectedVolumeSource {
                    sources: Some(vec![core::VolumeProjection {
                        service_account_token: Some(core::ServiceAccountTokenProjection {
                            audience: Some("sts.amazonaws.com".to_string()),
                            expiration_seconds: Some(3600),
                            path: "token".to_string(),
                        }),
                        ..Default::default()
                    }]),
                    ..Default::default()
                }),
                ..Default::default()
            });
        }

        // Ephemeral per-run buildah storage + build context + composite ctx.
        volumes.push(core::Volume {
            name: "forge-storage".to_string(),
            empty_dir: Some(core::EmptyDirVolumeSource::default()),
            ..Default::default()
        });
        if self.buildit_image.is_some() {
            volumes.push(core::Volume {
                name: BUILDIT_BIN_VOLUME.to_string(),
                empty_dir: Some(core::EmptyDirVolumeSource::default()),
                ..Default::default()
            });
        }

        // Pack delivery: the read-only ConfigMap holding the pack tarball + the writable emptyDir the
        // init-container extracts it into.
        if let Some(pack) = &self.opts.pack {
            volumes.push(core::Volume {
                name: PACK_CM_VOLUME.to_string(),
                config_map: Some(core::ConfigMapVolumeSource {
                    name: pack.configmap_name.clone(),
                    ..Default::default()
                }),
                ..Default::default()
            });
            volumes.push(core::Volume {
                name: PACK_WORKDIR_VOLUME.to_string(),
                empty_dir: Some(core::EmptyDirVolumeSource::default()),
                ..Default::default()
            });
        }

        // Persistent run state (see volume_mounts).
        if let Some(claim) = self.state_claim_name() {
            volumes.push(core::Volume {
                name: "run-state".to_string(),
                persistent_volume_claim: Some(core::PersistentVolumeClaimVolumeSource {
                    claim_name: claim,
                    ..Default::default()
                }),
                ..Default::default()
            });
        }

        volumes
    }

    fn resources(&self) -> core::ResourceRequirements {
        resources(self.profile)
    }

    /// Pod-spec `hostAliases` from the cluster profile,
    /// grouped by IP with hostnames sorted (BTreeMap order) so the render is deterministic.
    fn host_aliases(&self) -> Option<Vec<core::HostAlias>> {
        let mut by_ip: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (hostname, ip) in self.profile.cluster.host_aliases.iter() {
            by_ip
                .entry(ip.to_string())
                .or_default()
                .push(hostname.to_string());
        }
        if by_ip.is_empty() {
            return None;
        }
        Some(
            by_ip
                .into_iter()
                .map(|(ip, hostnames)| core::HostAlias {
                    ip,
                    hostnames: Some(hostnames),
                })
                .collect(),
        )
    }
}
