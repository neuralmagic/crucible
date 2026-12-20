use crate::deploy::render::kube::buildit::{BUILDER_ADMISSION_POLICY, BUILDER_NETPOL};
use crate::deploy::render::kube::roles::SPIRE_READER;
use crate::deploy::render::kube::wrapper::MAX_PLAYBOOK_STARTS;
use crate::deploy::render::kube::*;
use crate::openshell::grpc::GATEWAY_PORT;

/// A plain single-domain manifest (no `[composite]` table) plus its `[deploy]` block must render the
/// same loop pod + RBAC shape as a composite, a single domain is a degenerate composite of one
/// component. Mirrors the two composite render tests above; inline TOML, no fixture file on disk.
#[test]
fn single_domain_renders_from_manifest_plus_profile() {
    let manifest: Manifest = toml::from_str(
        r#"
            [repo]
            path = "."
            [agent]
            backend = "openshell"
            goal = "shrink p95"
            sandbox_image = "registry.example.com/alpha-sandbox:latest"
            [deploy]
            deploy_name = "alpha"
            [deploy.buildah]
            registry = "registry.example.com/alpha-candidate"
            dockerfile = "Dockerfile"
            [deploy.env]
            ALPHA_DEPLOY = "alpha"
        "#,
    )
    .expect("manifest parses");

    let profile: DeployProfile = toml::from_str(
        r#"
            [cluster]
            loop_namespace = "autoresearch"
            rig_namespace = "rig"
            service_account = "autoresearch-publisher"
            supervisor_image = "registry.example.com/openshell-supervisor:latest"
            [image]
            loop = "registry.example.com/crucible-loop:latest"
            pull_secret = "quay-pull"
        "#,
    )
    .expect("profile parses");

    let dir = std::path::Path::new("/opt/crucible/domains/alpha");
    let input = RenderInput::from_manifest(&manifest, "alpha").expect("render input");
    let yaml = render(
        input,
        dir,
        "crucible.toml",
        &profile,
        &RenderOpts {
            iterations: 1,
            max_cost: 0.0,
            digests: None,
            pr_repo: None,
            pack: None,
            clusters_file: None,
            harness: None,
            model: None,
            playbook: None,
            platform: None,
            cluster: None,
        },
    )
    .expect("render");

    let docs: Vec<&str> = yaml.split("\n---\n").collect();
    assert_eq!(docs.len(), 3, "pod + rbac + netpol");
    assert!(docs[0].contains("kind: Pod"));
    assert!(docs[1].contains("kind: RoleBinding"));
    assert!(docs[2].contains("kind: NetworkPolicy"));
    assert!(
        docs[0].contains("name: alpha-loop"),
        "pod named from [deploy]'s name arg"
    );

    assert!(
        yaml.contains("value: registry.example.com/alpha-candidate"),
        "FORGE_REGISTRY from [deploy].buildah"
    );
    assert!(
        yaml.contains("name: ALPHA_DEPLOY"),
        "hook env passed through"
    );
    // This profile names no [secrets]. Nothing may claim a credential that was never mounted:
    // a REGISTRY_AUTH_FILE pointing at an absent path breaks even an anonymous pull.
    assert!(
        !yaml.contains("REGISTRY_AUTH_FILE"),
        "no pull authfile mounted => no REGISTRY_AUTH_FILE"
    );
    assert!(
        !yaml.contains("FORGE_AUTHFILE"),
        "no push authfile mounted => no FORGE_AUTHFILE"
    );
    assert!(
        !yaml.contains("podman login"),
        "registry auth is env, never a login shell-out with a password on argv"
    );
    assert!(!yaml.contains("BROKER_MEASURE_CMD"), "{yaml}");
    assert!(
        yaml.contains("D=/opt/crucible/domains/alpha"),
        "wrapper resolves the domain dir"
    );

    // The `crucible ps` selector labels, on a single-domain render too.
    assert!(docs[0].contains("app.kubernetes.io/managed-by: crucible"));
    assert!(docs[0].contains("crucible/run: alpha"));

    // The default architecture and, with no avoid-list in the profile, nothing else.
    assert!(yaml.contains("key: kubernetes.io/arch") && yaml.contains("- amd64"));
    assert!(
        !yaml.contains("kubernetes.io/hostname"),
        "no avoid-list: {yaml}"
    );
    // Backward compat: a baked-domain render (no pack) emits NO ConfigMap and no pack-staging.
    assert!(
        !yaml.contains("kind: ConfigMap"),
        "a baked-domain render carries no pack ConfigMap: {yaml}"
    );
    assert!(
        !yaml.contains("initContainers") && !yaml.contains("pack-stage"),
        "no pack-staging init-container on a baked-domain render"
    );
}

/// A minimal single-domain loop manifest (openshell backend), shared by the run-session tests.
fn loop_manifest() -> Manifest {
    toml::from_str(
        r#"
            [repo]
            path = "."
            [agent]
            backend = "openshell"
            goal = "shrink p95"
            sandbox_image = "registry.example.com/alpha-sandbox:latest"
            [deploy]
            deploy_name = "alpha"
            [deploy.buildah]
            registry = "registry.example.com/alpha-candidate"
            dockerfile = "Dockerfile"
            [deploy.env]
            ALPHA_DEPLOY = "alpha"
        "#,
    )
    .expect("manifest parses")
}

fn render_loop_pod(profile: &DeployProfile) -> String {
    let manifest = loop_manifest();
    let dir = std::path::Path::new("/opt/crucible/domains/alpha");
    let input = RenderInput::from_manifest(&manifest, "alpha").expect("render input");
    render(
        input,
        dir,
        "crucible.toml",
        profile,
        &RenderOpts {
            iterations: 1,
            max_cost: 0.0,
            digests: None,
            pr_repo: None,
            pack: None,
            clusters_file: None,
            harness: None,
            model: None,
            playbook: None,
            platform: None,
            cluster: None,
        },
    )
    .expect("render")
}

/// A loop pod with `[cluster].ingest_url` set learns the controller's URL, and the wrapper
/// guards the `SESSION` delimiter behind its absence, since crucible uploads the session as
/// the run's evidence instead. It mounts no ServiceAccount token: the run token rides the
/// run's Secret, which the controller stamps at dispatch.
#[test]
fn loop_pod_with_ingest_url_uploads_the_session_to_the_controller() {
    let profile: DeployProfile = toml::from_str(
        r#"
            [cluster]
            loop_namespace = "autoresearch"
            rig_namespace = "rig"
            service_account = "autoresearch-publisher"
            supervisor_image = "registry.example.com/openshell-supervisor:latest"
            ingest_url = "http://crucible-controller.autoresearch.svc:8080"
            [image]
            loop = "registry.example.com/crucible-loop:latest"
            pull_secret = "quay-pull"
        "#,
    )
    .expect("profile parses");

    let yaml = render_loop_pod(&profile);

    assert!(
            yaml.contains(
                "name: CRUCIBLE_CONTROLLER_URL\n      value: http://crucible-controller.autoresearch.svc:8080"
            ),
            "{yaml}"
        );
    assert!(
            yaml.contains(
                "if [ -z \"${CRUCIBLE_CONTROLLER_URL:-}\" ] || [ -e \"$D/state/session.undelivered\" ]; then"
            ),
            "the SESSION delimiter dump runs without a controller or after a failed upload: {yaml}"
        );
    for gone in [
        "CRUCIBLE_INGEST_URL",
        "CRUCIBLE_INGEST_TOKEN_PATH",
        "crucible-ingest-token",
        "audience: crucible-ingest",
    ] {
        assert!(!yaml.contains(gone), "{gone} in a run pod: {yaml}");
    }
    assert!(yaml.contains("automountServiceAccountToken: false"));
}

/// Without a controller URL a loop pod carries no upload env, and the wrapper still emits the
/// `SESSION` delimiter (guarded, but the guard is TRUE when the env is absent) so an old controller
/// scrapes the session exactly as before, the fallback the migration keeps until R4.
#[test]
fn loop_pod_without_ingest_url_keeps_the_delimiter_and_no_scaffolding() {
    let profile: DeployProfile = toml::from_str(
        r#"
            [cluster]
            loop_namespace = "autoresearch"
            rig_namespace = "rig"
            service_account = "autoresearch-publisher"
            supervisor_image = "registry.example.com/openshell-supervisor:latest"
            [image]
            loop = "registry.example.com/crucible-loop:latest"
            pull_secret = "quay-pull"
        "#,
    )
    .expect("profile parses");

    let yaml = render_loop_pod(&profile);

    assert!(
        !yaml.contains("name: CRUCIBLE_CONTROLLER_URL"),
        "no controller env without a URL: {yaml}"
    );
    assert!(
        yaml.contains("SESSION (rc="),
        "the SESSION delimiter is still emitted"
    );
    assert!(yaml.contains(
            "if [ -z \"${CRUCIBLE_CONTROLLER_URL:-}\" ] || [ -e \"$D/state/session.undelivered\" ]; then"
        ));
}

/// The manifest + a fake single-domain profile, plus a pack dir on disk with a NESTED
/// `tools/measure.sh`. A minimal helper the pack tests share.
fn pack_manifest_and_profile() -> (Manifest, DeployProfile) {
    let manifest: Manifest = toml::from_str(
        r#"
            [repo]
            path = "."
            [agent]
            backend = "openshell"
            goal = "shrink p95"
            sandbox_image = "registry.example.com/alpha-sandbox:latest"
            [deploy]
            deploy_name = "alpha"
            [deploy.buildah]
            registry = "registry.example.com/alpha-candidate"
            dockerfile = "Dockerfile"
            [deploy.env]
            ALPHA_DEPLOY = "alpha"
        "#,
    )
    .expect("manifest parses");
    let profile: DeployProfile = toml::from_str(
        r#"
            [cluster]
            loop_namespace = "autoresearch"
            rig_namespace = "rig"
            service_account = "autoresearch-publisher"
            supervisor_image = "registry.example.com/openshell-supervisor:latest"
            [image]
            loop = "registry.example.com/crucible-loop:latest"
            pull_secret = "quay-pull"
        "#,
    )
    .expect("profile parses");
    (manifest, profile)
}

/// A self-cleaning scratch dir (crucible has no `tempfile` dep). Unique per call so tests can run
/// in parallel; the `Drop` best-effort removes the tree.
struct Scratch(std::path::PathBuf);
impl Scratch {
    fn new(tag: &str) -> Self {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "crucible-render-test-{}-{tag}-{n}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir scratch");
        Scratch(dir)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Write a pack tree with a nested `tools/measure.sh` into `dir`, returning the manifest dir. The
/// `state/` dir is written too, to prove the walker skips it.
fn write_pack_dir(root: &Path) {
    std::fs::create_dir_all(root.join("tools")).expect("mkdir tools");
    std::fs::create_dir_all(root.join("state")).expect("mkdir state");
    std::fs::write(root.join("crucible.toml"), "# pack manifest\n").expect("crucible.toml");
    std::fs::write(root.join("goal.md"), "# goal\n").expect("goal.md");
    std::fs::write(root.join("tools/measure.sh"), "#!/bin/sh\necho 1\n").expect("measure.sh");
    std::fs::write(root.join("state/session.jsonl"), "STALE").expect("state file");
}

/// A PACK render (the controller path) emits a ConfigMap alongside the pod, carrying every pack
/// file, and grows the pod a pack-staging init-container + the two pack volumes, so the loop image
/// that never baked this domain still finds the manifest at the path the wrapper resolves.
#[test]
fn pack_render_emits_configmap_and_pod_with_staging() {
    let (manifest, profile) = pack_manifest_and_profile();
    let tmp = Scratch::new("pack-cm");
    let dir = tmp.path().join("llm-d_llm-d-router_1650");
    std::fs::create_dir_all(&dir).expect("mkdir pack");
    write_pack_dir(&dir);

    let input =
        RenderInput::from_manifest(&manifest, "llm-d_llm-d-router_1650").expect("render input");
    let yaml = render(
        input,
        &dir,
        "crucible.toml",
        &profile,
        &RenderOpts {
            iterations: 7,
            max_cost: 25.0,
            digests: None,
            pr_repo: None,
            pack: Some(PackDelivery {
                configmap_name: "crucible-run-llm-d-1650-pack".to_string(),
                run_name: "alpha".to_string(),
                inputs: Default::default(),
            }),
            clusters_file: None,
            harness: None,
            model: None,
            playbook: None,
            platform: None,
            cluster: None,
        },
    )
    .expect("render");

    let docs: Vec<&str> = yaml.split("\n---\n").collect();
    assert_eq!(docs.len(), 4, "pod + rbac + netpol + configmap: {yaml}");
    assert!(docs[0].contains("kind: Pod"));
    // The run knobs reach the loop wrapper: a real iteration count + cost budget, not the stale
    // `--iterations=1` / no-`--max-cost` that cut the first dispatched run off.
    assert!(
        docs[0].contains("--iterations=7") && docs[0].contains("--max-cost=25"),
        "the loop wrapper carries the run's iteration + budget knobs: {}",
        docs[0]
    );
    let cm = docs
        .iter()
        .find(|d| d.contains("kind: ConfigMap"))
        .expect("a ConfigMap doc");
    assert!(
        cm.contains("name: crucible-run-llm-d-1650-pack"),
        "CM named from the controller-supplied name: {cm}"
    );
    // The whole pack rides one binary key; no file is spelled out as its own key.
    assert!(
        cm.contains("binaryData:") && cm.contains("pack.tar.gz:"),
        "{cm}"
    );
    assert!(!cm.contains("\ndata:"), "no per-file text keys: {cm}");
    assert!(cm.contains("immutable: true"), "pack CM is immutable");

    // The pod mounts the CM by the same name and stages it into the domain dir the wrapper resolves.
    assert!(
        docs[0].contains("name: crucible-run-llm-d-1650-pack"),
        "pod volume refs the CM"
    );
    assert!(docs[0].contains("pack-stage"), "the staging init-container");
    assert!(
            docs[0].contains(
                "tar -xzf /opt/crucible/pack-src/pack.tar.gz -C /opt/crucible/domains/llm-d_llm-d-router_1650"
            ),
            "init extracts the pack tarball into the writable domain dir: {}",
            docs[0]
        );
    assert!(
        docs[0].contains(
            "- configMap:\n      name: crucible-run-llm-d-1650-pack\n    name: pack-cm\n"
        ),
        "the pack volume mounts the whole ConfigMap, no per-file items: {}",
        docs[0]
    );
    // The main container mounts the writable emptyDir at the domain path (so STEER.md/state writes).
    assert!(docs[0].contains("mountPath: /opt/crucible/domains/llm-d_llm-d-router_1650"));
    assert!(
        !yaml.contains(RUN_INPUTS_KEY),
        "a run without inputs has no inputs key or extraction"
    );
}

/// A delivery under ConfigMap name `cm` carrying `inputs`.
fn delivery(inputs: BTreeMap<PackFilePath, Vec<u8>>) -> PackDelivery {
    PackDelivery {
        configmap_name: "cm".to_string(),
        run_name: "run".to_string(),
        inputs,
    }
}

/// Per-run inputs ride their own key, the pack key stays the pack's own tarball, and
/// `pack-stage` extracts the inputs over the pack, excluded paths included.
#[test]
fn run_inputs_ride_beside_the_pack_and_stage_over_it() {
    let (manifest, profile) = pack_manifest_and_profile();
    let tmp = Scratch::new("inputs");
    let dir = tmp.path().join("llm-d_llm-d-router_1650");
    std::fs::create_dir_all(&dir).expect("mkdir pack");
    write_pack_dir(&dir);
    let inputs = BTreeMap::from([
        ("goal.md".parse().expect("path"), b"# steered\n".to_vec()),
        ("state/cursor.json".parse().expect("path"), b"{}".to_vec()),
    ]);

    let mut cm = pack_configmap(&dir, &delivery(inputs.clone()), "ns").expect("configmap");
    let mut data = cm.binary_data.take().expect("binary data");
    assert_eq!(
        data.keys().map(String::as_str).collect::<Vec<_>>(),
        vec![RUN_INPUTS_KEY, PACK_TARBALL_KEY]
    );
    let pack = data.remove(PACK_TARBALL_KEY).expect("pack").0;
    assert_eq!(
        pack,
        delivered_tarball(&dir),
        "the pack key ignores the inputs"
    );
    let staged = data.remove(RUN_INPUTS_KEY).expect("inputs").0;
    assert_eq!(
        unpack_delivery(&staged),
        vec![
            ("goal.md".to_string(), 0o755, b"# steered\n".to_vec()),
            ("state/cursor.json".to_string(), 0o755, b"{}".to_vec()),
        ]
    );

    let out = tmp.path().join("domain");
    std::fs::create_dir_all(&out).expect("mkdir domain");
    for (key, bytes) in [(PACK_TARBALL_KEY, &pack), (RUN_INPUTS_KEY, &staged)] {
        let path = tmp.path().join(key);
        std::fs::write(&path, bytes).expect("write");
        let status = std::process::Command::new("tar")
            .arg("-xzf")
            .arg(&path)
            .arg("-C")
            .arg(&out)
            .status()
            .expect("run tar");
        assert!(status.success(), "tar -xzf {key} exits 0");
    }
    assert_eq!(
        std::fs::read(out.join("goal.md")).expect("goal"),
        b"# steered\n"
    );
    assert_eq!(
        std::fs::read(out.join("state/cursor.json")).expect("cursor"),
        b"{}"
    );
    assert_eq!(
        std::fs::read(out.join("tools/measure.sh")).expect("measure"),
        b"#!/bin/sh\necho 1\n"
    );

    let input =
        RenderInput::from_manifest(&manifest, "llm-d_llm-d-router_1650").expect("render input");
    let yaml = render(
        input,
        &dir,
        "crucible.toml",
        &profile,
        &RenderOpts {
            pack: Some(delivery(inputs)),
            ..RenderOpts::default()
        },
    )
    .expect("render");
    let domain = "-C /opt/crucible/domains/llm-d_llm-d-router_1650\n";
    let extract = |key: &str| {
        yaml.find(&format!("tar -xzf /opt/crucible/pack-src/{key} {domain}"))
            .unwrap_or_else(|| panic!("pack-stage extracts {key}: {yaml}"))
    };
    assert!(
        extract(PACK_TARBALL_KEY) < extract(RUN_INPUTS_KEY),
        "the inputs land over the pack"
    );
}

/// Under a run-state claim, `pack-stage` mounts the claim where the main container does, so
/// an input under `state/` is extracted onto the claim the run reads rather than into the
/// emptyDir the claim hides.
#[test]
fn pack_stage_writes_state_inputs_onto_the_run_state_claim() {
    let (manifest, mut profile) = pack_manifest_and_profile();
    profile.cluster.state_pvc = Some(crate::deploy::profile::StatePvc::Existing(
        "shared".to_string(),
    ));
    let tmp = Scratch::new("state-inputs");
    let dir = tmp.path().join("alpha");
    std::fs::create_dir_all(&dir).expect("mkdir pack");
    write_pack_dir(&dir);
    let input = RenderInput::from_manifest(&manifest, "alpha").expect("render input");
    let yaml = render(
        input,
        &dir,
        "crucible.toml",
        &profile,
        &RenderOpts {
            pack: Some(delivery(BTreeMap::from([(
                "state/cursor.json".parse().expect("path"),
                b"{}".to_vec(),
            )]))),
            ..RenderOpts::default()
        },
    )
    .expect("render");
    let pod: core::Pod = serde_norway::from_str(
        yaml.split("\n---\n")
            .find(|d| d.contains("kind: Pod"))
            .expect("a Pod doc"),
    )
    .expect("pod parses");
    let spec = pod.spec.expect("pod spec");
    let mounts = |c: &core::Container| {
        c.volume_mounts
            .iter()
            .flatten()
            .filter(|m| m.name == "run-state")
            .map(|m| (m.mount_path.clone(), m.sub_path.clone()))
            .collect::<Vec<_>>()
    };
    let claim = vec![(
        "/opt/crucible/domains/alpha/state".to_string(),
        Some("state/alpha".to_string()),
    )];
    let stage = spec
        .init_containers
        .iter()
        .flatten()
        .find(|c| c.name == "pack-stage")
        .expect("pack-stage");
    assert_eq!(mounts(stage), claim, "pack-stage writes onto the claim");
    assert_eq!(
        mounts(&spec.containers[0]),
        claim,
        "the run reads the claim"
    );

    profile.cluster.state_pvc = None;
    let yaml = render(
        RenderInput::from_manifest(&manifest, "alpha").expect("render input"),
        &dir,
        "crucible.toml",
        &profile,
        &RenderOpts {
            pack: Some(delivery(BTreeMap::new())),
            ..RenderOpts::default()
        },
    )
    .expect("render");
    assert!(
        !yaml.contains("run-state"),
        "no claim, no claim mount: {yaml}"
    );
}

/// The tarball the pack ConfigMap for `dir` delivers.
fn delivered_tarball(dir: &Path) -> Vec<u8> {
    let cm = pack_configmap(dir, &delivery(BTreeMap::new()), "ns").expect("configmap");
    cm.binary_data
        .expect("binary data")
        .remove(PACK_TARBALL_KEY)
        .expect("the pack tarball key")
        .0
}

/// Unpack a delivery tarball into `(path, mode, bytes)` rows, in archive order.
fn unpack_delivery(tarball: &[u8]) -> Vec<(String, u32, Vec<u8>)> {
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(tarball));
    archive
        .entries()
        .expect("tar entries")
        .map(|entry| {
            let mut entry = entry.expect("tar entry");
            let path = entry
                .path()
                .expect("entry path")
                .to_string_lossy()
                .into_owned();
            let mode = entry.header().mode().expect("entry mode");
            let mut bytes = Vec::new();
            std::io::Read::read_to_end(&mut entry, &mut bytes).expect("entry bytes");
            (path, mode, bytes)
        })
        .collect()
}

/// The delivered tarball holds every pack file at its nested path, executable, and skips the
/// pod-side `state/` dir, so extraction rebuilds the tree the loop expects.
#[test]
fn the_delivered_tarball_round_trips_the_tree() {
    let tmp = Scratch::new("tarball");
    let dir = tmp.path().join("pack");
    std::fs::create_dir_all(&dir).expect("mkdir pack");
    write_pack_dir(&dir);

    let rows = unpack_delivery(&delivered_tarball(&dir));

    assert_eq!(
        rows,
        vec![
            (
                "crucible.toml".to_string(),
                0o755,
                b"# pack manifest\n".to_vec()
            ),
            ("goal.md".to_string(), 0o755, b"# goal\n".to_vec()),
            (
                "tools/measure.sh".to_string(),
                0o755,
                b"#!/bin/sh\necho 1\n".to_vec()
            ),
        ]
    );
}

/// `pack-stage`'s own command, run with the system `tar`, rebuilds the pack tree with every file
/// executable, so the gate scripts run without a separate chmod.
#[test]
fn pack_stage_tar_extracts_an_executable_tree() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = Scratch::new("extract");
    let (dir, out) = (tmp.path().join("pack"), tmp.path().join("domain"));
    std::fs::create_dir_all(&dir).expect("mkdir pack");
    std::fs::create_dir_all(&out).expect("mkdir domain");
    write_pack_dir(&dir);
    let tarball = tmp.path().join(PACK_TARBALL_KEY);
    std::fs::write(&tarball, delivered_tarball(&dir)).expect("write");

    let status = std::process::Command::new("tar")
        .arg("-xzf")
        .arg(&tarball)
        .arg("-C")
        .arg(&out)
        .status()
        .expect("run tar");

    assert!(status.success(), "tar -xzf exits 0");
    let measure = out.join("tools/measure.sh");
    assert_eq!(
        std::fs::read(&measure).expect("measure.sh"),
        b"#!/bin/sh\necho 1\n"
    );
    let mode = std::fs::metadata(&measure)
        .expect("stat")
        .permissions()
        .mode();
    assert_ne!(mode & 0o111, 0, "measure.sh is executable: {mode:o}");
    assert!(!out.join("state").exists(), "state/ is never delivered");
}

/// The same tree yields the same bytes whatever the files' timestamps or the walk's timing, so
/// the in-process and command-line renders agree.
#[test]
fn the_delivered_tarball_is_byte_identical_for_the_same_tree() {
    let tmp = Scratch::new("deterministic");
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    for dir in [&a, &b] {
        std::fs::create_dir_all(dir).expect("mkdir pack");
        write_pack_dir(dir);
    }
    let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
    std::fs::File::options()
        .write(true)
        .open(b.join("goal.md"))
        .expect("open goal.md")
        .set_modified(old)
        .expect("set mtime");

    assert_eq!(delivered_tarball(&a), delivered_tarball(&b));
}

/// A pack whose gzipped tarball is over the delivery budget fails the render with the size, so
/// dispatch refuses it instead of the API server rejecting the ConfigMap.
#[test]
fn pack_over_the_delivery_budget_fails_the_render() {
    let tmp = Scratch::new("over-budget");
    let dir = tmp.path().join("pack");
    std::fs::create_dir_all(&dir).expect("mkdir pack");
    write_pack_dir(&dir);
    // Incompressible bytes: a xorshift stream, so gzip cannot shrink it under the budget.
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    let noise: Vec<u8> = (0..DELIVERY_BUDGET_BYTES + 64 * 1024)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect();
    std::fs::write(dir.join("blob.bin"), noise).expect("blob");

    let err = pack_configmap(&dir, &delivery(BTreeMap::new()), "ns").expect_err("over budget");

    match err.downcast_ref::<RenderError>() {
        Some(RenderError::PackOverDeliveryBudget { bytes, .. }) => {
            assert!(*bytes > DELIVERY_BUDGET_BYTES, "{bytes}");
        }
        other => panic!("expected PackOverDeliveryBudget, got {other:?}: {err:#}"),
    }
}

/// A pack holding a symlink is refused at render with the link named, not delivered without it.
#[test]
fn a_pack_with_a_symlink_is_refused() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path().join("pack");
    std::fs::create_dir_all(&dir).expect("mkdir pack");
    write_pack_dir(&dir);
    std::os::unix::fs::symlink("crucible.toml", dir.join("link.toml")).expect("symlink");

    let err = pack_configmap(&dir, &delivery(BTreeMap::new()), "ns").expect_err("symlink");

    assert!(format!("{err:#}").contains("link.toml"), "{err:#}");
}

#[test]
fn avoid_nodes_render_the_notin_affinity_on_every_pod() {
    let manifest: Manifest = toml::from_str(
        r#"
            [repo]
            path = "."
            [agent]
            backend = "openshell"
            goal = "shrink p95"
            sandbox_image = "registry.example.com/alpha-sandbox:latest"
            [deploy]
            deploy_name = "alpha"
        "#,
    )
    .expect("manifest parses");

    let profile: DeployProfile = toml::from_str(
        r#"
            [cluster]
            loop_namespace = "autoresearch"
            rig_namespace = "rig"
            service_account = "autoresearch-publisher"
            supervisor_image = "registry.example.com/openshell-supervisor:latest"
            avoid_nodes = ["g12e022", "g12e099"]
            [image]
            loop = "registry.example.com/crucible-loop:latest"
            pull_secret = "quay-pull"
        "#,
    )
    .expect("profile parses");

    let assert_notin = |yaml: &str, what: &str| {
        assert!(yaml.contains("nodeAffinity"), "{what}: {yaml}");
        assert!(
            yaml.contains("requiredDuringSchedulingIgnoredDuringExecution"),
            "{what}: required, not preferred"
        );
        assert!(yaml.contains("nodeSelectorTerms"), "{what}");
        assert!(yaml.contains("key: kubernetes.io/hostname"), "{what}");
        assert!(yaml.contains("operator: NotIn"), "{what}");
        assert!(
            yaml.contains("- g12e022") && yaml.contains("- g12e099"),
            "{what}: the exact hostnames: {yaml}"
        );
    };

    let input = RenderInput::from_manifest(&manifest, "alpha").expect("render input");
    let loop_yaml = render(
        input,
        std::path::Path::new("/opt/crucible/domains/alpha"),
        "crucible.toml",
        &profile,
        &RenderOpts {
            iterations: 1,
            max_cost: 0.0,
            digests: None,
            pr_repo: None,
            pack: None,
            clusters_file: None,
            harness: None,
            model: None,
            playbook: None,
            platform: None,
            cluster: None,
        },
    )
    .expect("render");
    let docs: Vec<&str> = loop_yaml.split("\n---\n").collect();
    assert_notin(docs[0], "loop pod");
    // Only the pod schedules; the RBAC + netpol don't grow an affinity.
    assert!(!docs[1].contains("affinity") && !docs[2].contains("affinity"));
}

/// The private-registry path: a profile naming both authfiles mounts them and points podman and
/// forge at the mounted paths. `REGISTRY_AUTH_FILE` is what lets the gateway's inherited `podman
/// system service` pull a private sandbox *and* a private supervisor, on any number of registries,
/// with any auth kind podman understands (basic, credHelpers, identitytoken).
#[test]
fn authfile_secrets_render_as_env_not_a_podman_login() {
    let manifest: Manifest = toml::from_str(
        r#"
            [repo]
            path = "."
            [agent]
            backend = "openshell"
            goal = "shrink p95"
            sandbox_image = "registry.internal:5000/alpha-sandbox:latest"
            [deploy]
            deploy_name = "alpha"
            [deploy.buildah]
            registry = "registry.internal:5000/alpha-candidate"
            dockerfile = "Dockerfile"
        "#,
    )
    .expect("manifest parses");

    // The supervisor lives on a *different* registry than the sandbox. Under the old
    // `podman login <registry-of-sandbox-image>` this was unpullable; one authfile covers both.
    let profile: DeployProfile = toml::from_str(
        r#"
            [cluster]
            loop_namespace = "autoresearch"
            rig_namespace = "rig"
            service_account = "autoresearch-publisher"
            supervisor_image = "ghcr.io/neuralmagic/openshell-supervisor:latest"
            [image]
            loop = "registry.internal:5000/crucible-loop:latest"
            pull_secret = "internal-pull"
            [secrets]
            pull_authfile = "internal-authfile"
            push_authfile = "internal-push"
        "#,
    )
    .expect("profile parses");

    let dir = std::path::Path::new("/opt/crucible/domains/alpha");
    let input = RenderInput::from_manifest(&manifest, "alpha").expect("render input");
    let yaml = render(
        input,
        dir,
        "crucible.toml",
        &profile,
        &RenderOpts {
            iterations: 1,
            max_cost: 0.0,
            digests: None,
            pr_repo: None,
            pack: None,
            clusters_file: None,
            harness: None,
            model: None,
            playbook: None,
            platform: None,
            cluster: None,
        },
    )
    .expect("render");

    assert!(yaml.contains("name: REGISTRY_AUTH_FILE"));
    assert!(
        yaml.contains(&format!("value: {PULL_AUTHFILE_PATH}")),
        "REGISTRY_AUTH_FILE points at the mounted authfile"
    );
    assert!(yaml.contains("name: FORGE_AUTHFILE"));
    assert!(yaml.contains("secretName: internal-authfile"), "pull mount");
    assert!(yaml.contains("secretName: internal-push"), "push mount");

    // The credential never passes through a shell, a python one-liner, or a process argv.
    assert!(!yaml.contains("podman login"));
    assert!(!yaml.contains("python3"));
}

/// A single-domain manifest with no `[deploy]` block can't be rendered, there's nothing to project
/// as the build/deploy target, so it must fail loudly with a fix-it, not render a hollow pod.
#[test]
fn single_domain_without_deploy_block_fails_with_clear_error() {
    let manifest: Manifest = toml::from_str(
        r#"
            [repo]
            path = "."
            [agent]
            backend = "command"
            agent_cmd = "./bump.nu"
            goal = "g"
        "#,
    )
    .expect("manifest parses");
    match RenderInput::from_manifest(&manifest, "alpha") {
        Ok(_) => panic!("expected an error: no [deploy] block"),
        Err(err) => assert!(
            err.to_string().contains("[deploy]"),
            "error names the missing block: {err}"
        ),
    }
}

/// A domain WITHOUT `[measure]` (the common config-tuning / live-deployment case) emits NO BROKER_CODEGEN_*
/// env at all, the `if let Some` guard keeps the existing render byte-clean.
#[test]
fn no_measure_section_emits_no_broker_codegen_env() {
    let profile: DeployProfile = toml::from_str(
        r#"
            [cluster]
            loop_namespace = "autoresearch"
            rig_namespace = "rig"
            service_account = "autoresearch-publisher"
            supervisor_image = "registry.example.com/openshell-supervisor:latest"
            [image]
            loop = "registry.example.com/crucible-loop:latest"
            pull_secret = "quay-pull"
        "#,
    )
    .expect("profile parses");
    let yaml = render_loop_pod(&profile);
    assert!(
        !yaml.contains("BROKER_CODEGEN"),
        "no [measure] => no codegen env: {yaml}"
    );
}

// --- kubernetes driver render tests ---

/// A helper that builds a kubernetes-driver profile from a minimal podman profile string by
/// injecting `sandbox_driver = "kubernetes"`.
fn k8s_profile(extra: &str) -> DeployProfile {
    let text = format!(
        r#"
            [cluster]
            loop_namespace = "autoresearch"
            rig_namespace = "rig"
            service_account = "autoresearch-publisher"
            supervisor_image = "registry.example.com/openshell-supervisor:latest"
            sandbox_driver = "kubernetes"
            {extra}
            [image]
            loop = "ghcr.io/neuralmagic/crucible:latest"
            pull_secret = "quay-pull"
            [secrets]
            pull_authfile = "quay-authfile"
        "#
    );
    toml::from_str(&text).expect("k8s profile parses")
}

/// buildah's capability set is opt-in per cluster: asking for it where AppArmor is the gate
/// gets the pod rejected by a restricted PSA/SCC rather than scheduled, so a profile that stays
/// silent must render exactly as before.
#[test]
fn buildah_capabilities_are_opt_in_per_cluster() {
    let with = render_k8s(&k8s_profile("buildah_capabilities = true"));
    assert!(
        with.contains("SYS_ADMIN") && with.contains("SETFCAP") && with.contains("SYS_RESOURCE"),
        "the declared cluster must get the capabilities buildah fails without"
    );
    assert!(
        with.contains("seccompProfile"),
        "seccomp must be Unconfined: RuntimeDefault is what blocks unshare"
    );

    let without = render_k8s(&k8s_profile(""));
    assert!(
        !without.contains("SYS_ADMIN"),
        "an undeclared cluster must not request capabilities it may not hold"
    );
    assert!(
        !without.contains("seccompProfile"),
        "an undeclared cluster keeps the restricted default"
    );
}

fn k8s_manifest() -> Manifest {
    loop_manifest()
}

fn render_k8s(profile: &DeployProfile) -> String {
    render_k8s_manifest(&k8s_manifest(), profile)
}

fn render_k8s_manifest(manifest: &Manifest, profile: &DeployProfile) -> String {
    let dir = std::path::Path::new("/opt/crucible/domains/alpha");
    let input = RenderInput::from_manifest(manifest, "alpha").expect("render input");
    render(
        input,
        dir,
        "crucible.toml",
        profile,
        &RenderOpts {
            iterations: 1,
            max_cost: 0.0,
            digests: None,
            pr_repo: None,
            pack: None,
            clusters_file: None,
            harness: None,
            model: None,
            playbook: None,
            platform: None,
            cluster: None,
        },
    )
    .expect("render")
}

/// The wrapper carries `--compute-driver=kubernetes` and the pod has the `status.podIP`
/// downward-API env var.
#[test]
fn kubernetes_wrapper_passes_compute_driver_flag() {
    let profile = k8s_profile("");
    let yaml = render_k8s(&profile);
    assert!(
        yaml.contains("--compute-driver=kubernetes"),
        "wrapper passes the compute driver: {yaml}"
    );
    assert!(
        !yaml.contains("privileged"),
        "never privileged under the kubernetes driver (sandboxes are sibling pods): {yaml}"
    );
    assert!(
        yaml.contains("name: CRUCIBLE_POD_IP"),
        "downward API pod IP env: {yaml}"
    );
    assert!(
        yaml.contains("fieldPath: status.podIP"),
        "pod IP from downward API: {yaml}"
    );
}

/// `state_pvc` makes a run survive its pod: the claim mounts over the domain's state/ dir,
/// the pod restarts on failure, and the wrapper passes `--resume` when a session log already
/// exists. Without it the pod stays one-shot (a restart would silently fresh-start a run).
#[test]
fn state_pvc_mounts_resumes_and_restarts_on_failure() {
    // String form references an existing claim, never generates one.
    let with = k8s_profile("state_pvc = \"deepgemm-state\"");
    let yaml = render_k8s(&with);
    assert!(yaml.contains("claimName: deepgemm-state"), "{yaml}");
    assert!(
        yaml.contains("mountPath: /opt/crucible/domains/alpha/state"),
        "{yaml}"
    );
    assert!(yaml.contains("restartPolicy: OnFailure"), "{yaml}");
    assert!(
        yaml.contains(r#"$([ -s "$D/state/session.jsonl" ] && echo --resume)"#),
        "{yaml}"
    );
    assert!(!yaml.contains("kind: PersistentVolumeClaim"), "{yaml}");
    // A named claim is shared, so this run's state is keyed under its own subtree.
    assert!(yaml.contains("subPath: state/alpha"), "{yaml}");

    let without = k8s_profile("");
    let yaml = render_k8s(&without);
    assert!(yaml.contains("restartPolicy: Never"), "{yaml}");
    assert!(!yaml.contains("--resume"), "{yaml}");
    assert!(!yaml.contains("run-state"), "{yaml}");
}

/// The subPath keying is for shared claims only, and adding it must not have perturbed the
/// no-state-pvc render: a profile without the knob renders exactly what it rendered before.
#[test]
fn state_subpath_only_for_shared_claims() {
    let dedicated = render_k8s(&k8s_profile(
        r#"[cluster.state_pvc]
            size = "2Gi"
            "#,
    ));
    assert!(dedicated.contains("claimName: alpha-state"), "{dedicated}");
    assert!(
        !dedicated.contains("subPath: state/alpha"),
        "a per-run claim mounts at its root: {dedicated}"
    );

    // Byte-identical: the only mounts carrying a subPath without state_pvc are the pull authfile
    // and (under pack delivery) the staged domain dir, neither of which this profile changes.
    let baseline = render_k8s(&k8s_profile(""));
    let subpaths: Vec<&str> = baseline
        .lines()
        .map(str::trim_start)
        .filter(|l| l.starts_with("subPath:"))
        .collect();
    assert_eq!(
        subpaths,
        vec!["subPath: auth.json"],
        "no state_pvc must render no run-state mount at all: {baseline}"
    );
}

/// Table form emits `<run>-state` with the profile's storage class, size, access modes,
/// labels, and annotations.
#[test]
fn state_pvc_template_generates_the_claim() {
    let profile = k8s_profile(
        r#"[cluster.state_pvc]
            storage_class = "shared-vast"
            size = "2Gi"
            access_modes = ["ReadWriteMany"]
            labels = { "cost-center" = "llm-d" }
            annotations = { "backup.example.com/policy" = "none" }
            "#,
    );
    let yaml = render_k8s(&profile);
    assert!(yaml.contains("kind: PersistentVolumeClaim"), "{yaml}");
    assert!(yaml.contains("name: alpha-state"), "{yaml}");
    assert!(yaml.contains("claimName: alpha-state"), "{yaml}");
    assert!(yaml.contains("storageClassName: shared-vast"), "{yaml}");
    assert!(yaml.contains("storage: 2Gi"), "{yaml}");
    assert!(yaml.contains("ReadWriteMany"), "{yaml}");
    assert!(yaml.contains("cost-center: llm-d"), "{yaml}");
    assert!(yaml.contains("backup.example.com/policy: none"), "{yaml}");
    // The render's own labels survive the merge.
    assert!(yaml.contains("crucible/run: alpha"), "{yaml}");
    assert!(yaml.contains("restartPolicy: OnFailure"), "{yaml}");

    assert!(
        toml::from_str::<DeployProfile>(
            r#"
                [cluster]
                loop_namespace = "a"
                rig_namespace = "a"
                service_account = "a"
                supervisor_image = "img"
                [cluster.state_pvc]
                access_modes = ["ReadWriteTypo"]
                [image]
                loop = "img"
                pull_secret = "s"
                "#
        )
        .is_err(),
        "an unknown access mode must fail at parse"
    );
}

/// A domain that builds in-pod (buildah deploy target or `[measure]`) gets AppArmor Unconfined
/// on the loop container: containerd's default profile denies the mount syscalls buildah needs,
/// even inside a user namespace. One without stays context-free for restricted PSA/SCC.
#[test]
fn kubernetes_loop_apparmor_scoped_to_building_domains() {
    let profile = k8s_profile("");
    // loop_manifest has [deploy.buildah] => the loop pod runs buildah itself.
    let yaml = render_k8s(&profile);
    assert!(
        yaml.contains("appArmorProfile") && yaml.contains("type: Unconfined"),
        "in-pod builds need AppArmor Unconfined on the loop container: {yaml}"
    );
    for (k, v) in [("STORAGE_DRIVER", "vfs"), ("BUILDAH_ISOLATION", "chroot")] {
        assert!(
            yaml.contains(&format!("name: {k}")) && yaml.contains(&format!("value: {v}")),
            "in-pod builds run buildah as {k}={v}: {yaml}"
        );
    }

    // deploy_name only (config tuning, no in-pod buildah) => no securityContext at all.
    let manifest: Manifest = toml::from_str(
        r#"
            [repo]
            path = "."
            [agent]
            backend = "openshell"
            goal = "shrink p95"
            sandbox_image = "registry.example.com/alpha-sandbox:latest"
            [deploy]
            deploy_name = "alpha"
        "#,
    )
    .expect("manifest parses");
    let input = RenderInput::from_manifest(&manifest, "alpha").expect("render input");
    let yaml = render(
        input,
        std::path::Path::new("/opt/crucible/domains/alpha"),
        "crucible.toml",
        &profile,
        &RenderOpts {
            iterations: 1,
            max_cost: 0.0,
            digests: None,
            pr_repo: None,
            pack: None,
            clusters_file: None,
            harness: None,
            model: None,
            playbook: None,
            platform: None,
            cluster: None,
        },
    )
    .expect("render");
    assert!(
        !yaml.contains("appArmorProfile"),
        "no in-pod builds => restricted-PSA-clean loop pod: {yaml}"
    );
    assert!(!yaml.contains("securityContext"), "{yaml}");
    assert!(
        !yaml.contains("STORAGE_DRIVER"),
        "no in-pod builds => no buildah env: {yaml}"
    );
}

/// GPU placement rides the loop pod as JSON the engine hands the driver unchanged, and a
/// profile without it adds nothing.
#[test]
fn kubernetes_projects_gpu_sandbox_placement_only_when_configured() {
    let placement = |profile: &DeployProfile| {
        kubernetes_sandbox_env(profile, "sandbox:dev")
            .unwrap()
            .into_iter()
            .find(|e| e.name == crate::openshell::placement::GPU_PLACEMENT_ENV)
            .and_then(|e| e.value)
    };
    assert_eq!(placement(&k8s_profile("")), None);

    let profile = k8s_profile(
        r#"
            [cluster.gpu_sandbox]
            runtime_class_name = "nvidia"
            node_selector = { "nvidia.com/gpu.present" = "true" }
            [[cluster.gpu_sandbox.tolerations]]
            key = "nvidia.com/gpu"
            operator = "Exists"
            effect = "NoSchedule"
            "#,
    );
    let raw = placement(&profile).expect("a configured placement is projected");
    let back: crate::openshell::placement::GpuPlacement =
        serde_json::from_str(&raw).expect("the projection parses back");
    assert_eq!(back, profile.cluster.gpu_sandbox);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&raw).expect("json"),
        serde_json::json!({
            "node_selector": {"nvidia.com/gpu.present": "true"},
            "tolerations": [{"key": "nvidia.com/gpu", "operator": "Exists", "effect": "NoSchedule"}],
            "runtime_class_name": "nvidia",
        }),
        "the keys are the driver's pod config keys and a toleration is the Kubernetes shape"
    );
}

fn loop_pod_env(yaml: &str, name: &str) -> Option<String> {
    let pod: core::Pod = serde_norway::from_str(yaml.split("\n---\n").next()?).ok()?;
    pod.spec?
        .containers
        .into_iter()
        .flat_map(|c| c.env.unwrap_or_default())
        .find(|e| e.name == name)?
        .value
}

fn loop_pod_service_account(yaml: &str) -> Option<String> {
    let pod: core::Pod = serde_norway::from_str(yaml.split("\n---\n").next()?).ok()?;
    pod.spec?.service_account_name
}

/// Sandbox pods run as the loop SA unless the profile names a separate sandbox account, and
/// naming one moves only the sandbox: the loop pod and the sandbox RBAC the in-pod gateway
/// uses stay on the loop SA.
#[test]
fn sandbox_service_account_defaults_to_the_loop_sa_and_moves_only_the_sandbox() {
    let default = render_k8s(&k8s_profile(""));
    assert_eq!(
        loop_pod_env(&default, "CRUCIBLE_SANDBOX_SERVICE_ACCOUNT").as_deref(),
        Some("autoresearch-publisher")
    );

    let split = render_k8s(&k8s_profile(
        r#"sandbox_service_account = "autoresearch-sandbox""#,
    ));
    assert_eq!(
        loop_pod_env(&split, "CRUCIBLE_SANDBOX_SERVICE_ACCOUNT").as_deref(),
        Some("autoresearch-sandbox")
    );
    assert_eq!(
        loop_pod_service_account(&split).as_deref(),
        Some("autoresearch-publisher")
    );
    assert!(
        split.contains("name: autoresearch-publisher-sandbox"),
        "the gateway's sandbox RBAC stays on the loop SA: {split}"
    );
    assert!(
        !split.contains("name: autoresearch-sandbox\n"),
        "no RBAC object binds the sandbox SA: {split}"
    );
}

/// A profile `sandbox_namespace` moves the sandboxes, the gateway's sandbox Role and its
/// binding there, and the loop pod admits sandbox traffic only from that namespace. The
/// binding's subject stays the loop SA in the loop namespace.
/// Isolated sandboxes run as an account of their own in the sandbox namespace, which the
/// render creates; the loop's account does not exist there.
#[test]
fn isolated_sandboxes_get_an_account_of_their_own() {
    let moved = render_k8s(&k8s_profile(r#"sandbox_namespace = "crucible-sandboxes""#));
    assert_eq!(
        loop_pod_env(&moved, "CRUCIBLE_SANDBOX_SERVICE_ACCOUNT").as_deref(),
        Some("crucible-sandbox")
    );
    let accounts: Vec<serde_json::Value> = serde_norway::Deserializer::from_str(&moved)
        .map(|d| <serde_json::Value as serde::Deserialize>::deserialize(d).unwrap())
        .filter(|d| d["kind"] == "ServiceAccount")
        .collect();
    assert!(
        accounts
            .iter()
            .any(|a| a["metadata"]["name"] == "crucible-sandbox"
                && a["metadata"]["namespace"] == "crucible-sandboxes"),
        "{moved}"
    );
    let named = render_k8s(&k8s_profile(
        "sandbox_namespace = \"crucible-sandboxes\"\nsandbox_service_account = \"team-sandbox\"",
    ));
    assert_eq!(
        loop_pod_env(&named, "CRUCIBLE_SANDBOX_SERVICE_ACCOUNT").as_deref(),
        Some("team-sandbox")
    );
    assert!(named.contains("name: team-sandbox\n"), "{named}");
}

/// The controller discovers each cluster's SPIRE, so its identity on the cluster may read the
/// resources discovery reads and the keys, and nothing else of SPIRE's.
#[test]
fn the_sandbox_reader_may_read_its_clusters_spire() {
    let readers = "sandbox_namespace = \"crucible-sandboxes\"\n\
                       sandbox_readers = [\"crucible-control/crucible-controller\"]";
    let docs = |extra: &str| -> Vec<serde_json::Value> {
        render_k8s(&k8s_profile(extra))
            .split("\n---\n")
            .map(|d| serde_norway::from_str(d).expect("yaml doc"))
            .filter(|d: &serde_json::Value| d["metadata"]["name"] == SPIRE_READER)
            .collect()
    };
    let k8s = docs(readers);
    let role = k8s.iter().find(|d| d["kind"] == "Role").expect("a Role");
    assert_eq!(role["metadata"]["namespace"], "spire-server");
    assert_eq!(
        role["rules"],
        serde_json::json!([
            {"apiGroups": [""], "resources": ["services/proxy"], "verbs": ["get"],
             "resourceNames": ["spire-spiffe-oidc-discovery-provider",
                               "http:spire-spiffe-oidc-discovery-provider:80"]},
            {"apiGroups": [""], "resources": ["configmaps"], "verbs": ["get"],
             "resourceNames": ["spire-server"]},
        ])
    );
    assert!(k8s.iter().all(|d| d["kind"] != "ClusterRole"));
    let binding = k8s.iter().find(|d| d["kind"] == "RoleBinding").unwrap();
    assert_eq!(binding["subjects"][0]["name"], "crucible-controller");

    let ocp = docs(&format!("{readers}\nplatform = \"openshift\""));
    let role = ocp.iter().find(|d| d["kind"] == "Role").unwrap();
    assert_eq!(
        role["metadata"]["namespace"],
        "zero-trust-workload-identity-manager"
    );
    assert_eq!(role["rules"].as_array().unwrap().len(), 1, "keys only");
    let cluster_role = ocp.iter().find(|d| d["kind"] == "ClusterRole").unwrap();
    let resources: Vec<&str> = cluster_role["rules"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["resources"][0].as_str().unwrap())
        .collect();
    assert_eq!(
        resources,
        [
            "zerotrustworkloadidentitymanagers",
            "spireoidcdiscoveryproviders"
        ]
    );
    assert!(ocp.iter().any(|d| d["kind"] == "ClusterRoleBinding"));

    let profile = k8s_profile(&format!("{readers}\nplatform = \"openshift\""));
    let manifest = k8s_manifest();
    let input = RenderInput::from_manifest(&manifest, "alpha").expect("render input");
    let flagged = render(
        input,
        std::path::Path::new("/opt/crucible/domains/alpha"),
        "crucible.toml",
        &profile,
        &RenderOpts {
            platform: Some(forge::fleet::Platform::Kubernetes),
            ..RenderOpts::default()
        },
    )
    .expect("render");
    let role: serde_json::Value = flagged
        .split("\n---\n")
        .map(|d| serde_norway::from_str::<serde_json::Value>(d).expect("yaml doc"))
        .find(|d| d["metadata"]["name"] == SPIRE_READER && d["kind"] == "Role")
        .expect("a Role");
    assert_eq!(
        role["metadata"]["namespace"], "spire-server",
        "--platform wins over the profile's platform"
    );

    assert!(
        docs("sandbox_namespace = \"crucible-sandboxes\"").is_empty(),
        "no reader, no grant"
    );
}

#[test]
fn an_isolated_gateway_leaves_the_loop_sa_no_verbs_in_the_sandbox_namespace() {
    let moved = render_k8s(&k8s_profile(r#"sandbox_namespace = "crucible-sandboxes""#));
    let docs: Vec<serde_json::Value> = moved
        .split("\n---\n")
        .map(|d| serde_norway::from_str(d).expect("yaml doc"))
        .collect();
    let names_loop_sa = |d: &serde_json::Value| {
        d["subjects"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|s| s["name"] == "autoresearch-publisher" && s["namespace"] == "autoresearch")
    };
    for d in &docs {
        let kind = d["kind"].as_str().unwrap_or_default();
        let grants_in_sandbox_ns = (kind == "RoleBinding"
            && d["metadata"]["namespace"] == "crucible-sandboxes")
            || kind == "ClusterRoleBinding";
        assert!(
            !(grants_in_sandbox_ns && names_loop_sa(d)),
            "the loop SA is granted verbs that reach the sandbox namespace: {d}"
        );
    }
    let netpol = docs
        .iter()
        .find(|d| d["kind"] == "NetworkPolicy")
        .expect("netpol");
    let ports: Vec<i64> = netpol["spec"]["ingress"][0]["ports"]
        .as_array()
        .expect("ports")
        .iter()
        .filter_map(|p| p["port"].as_i64())
        .collect();
    assert!(
        !ports.contains(&i64::from(GATEWAY_PORT)),
        "the gateway no longer listens in the loop pod: {ports:?}"
    );

    let shared = render_k8s(&k8s_profile(""));
    assert!(
        shared.contains("name: autoresearch-publisher-sandbox"),
        "without a sandbox namespace the in-pod gateway keeps the loop SA's RBAC"
    );
}

/// The controller's signing key Secret sits in the controller's own namespace, the one its
/// identity in `sandbox_readers` lives in. Nothing the loop render emits may let the loop SA
/// read Secrets there, or anywhere through a cluster-wide grant.
#[test]
fn the_loop_sa_is_never_granted_secrets_in_the_controller_namespace() {
    for extra in [
        "",
        "sandbox_namespace = \"crucible-sandboxes\"\nsandbox_readers = [\"crucible-control/crucible-controller\"]",
    ] {
        let yaml = render_k8s(&k8s_profile(extra));
        let docs: Vec<serde_json::Value> = yaml
            .split("\n---\n")
            .map(|d| serde_norway::from_str(d).expect("yaml doc"))
            .collect();
        let names_loop_sa =
            |d: &serde_json::Value| {
                d["subjects"].as_array().into_iter().flatten().any(|s| {
                    s["name"] == "autoresearch-publisher" && s["namespace"] == "autoresearch"
                })
            };
        let role_grants_secrets = |kind: &str, name: &serde_json::Value| {
            docs.iter()
                .filter(|d| d["kind"] == kind && d["metadata"]["name"] == *name)
                .flat_map(|d| d["rules"].as_array().cloned().unwrap_or_default())
                .any(|rule| {
                    rule["resources"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .any(|r| r == "secrets" || r == "*")
                })
        };
        for d in docs.iter().filter(|d| names_loop_sa(d)) {
            let kind = d["kind"].as_str().unwrap_or_default();
            let role_kind = d["roleRef"]["kind"].as_str().unwrap_or_default();
            let role = &d["roleRef"]["name"];
            assert_ne!(
                d["metadata"]["namespace"], "crucible-control",
                "a binding for the loop SA in the controller namespace: {d}"
            );
            if kind == "ClusterRoleBinding" || role_kind == "ClusterRole" {
                assert!(
                    !role_grants_secrets("ClusterRole", role),
                    "a cluster role bound to the loop SA reaches Secrets: {d}"
                );
                assert!(
                    !matches!(role.as_str(), Some("admin" | "edit" | "cluster-admin"))
                        || d["metadata"]["namespace"] == "rig",
                    "a built-in role bound to the loop SA outside the rig namespace: {d}"
                );
            }
        }
    }
}

#[test]
fn the_controller_identity_is_granted_dispatch_in_the_loop_namespace() {
    let none = render_k8s(&k8s_profile(""));
    assert!(!none.contains("name: crucible-dispatch"), "{none}");
    for extra in [
        "sandbox_readers = [\"crucible-control/crucible-controller\"]",
        "sandbox_namespace = \"crucible-sandboxes\"\nsandbox_readers = [\"crucible-control/crucible-controller\"]",
    ] {
        let yaml = render_k8s(&k8s_profile(extra));
        let role = rendered_roles(&yaml)
            .into_iter()
            .find(|r| r.metadata.name.as_deref() == Some("crucible-dispatch"))
            .unwrap_or_else(|| panic!("no dispatch Role: {yaml}"));
        assert_eq!(role.metadata.namespace.as_deref(), Some("autoresearch"));
        let rules = role.rules.unwrap_or_default();
        assert_eq!(rules, crate::deploy::render::dispatch::rules());
        let mut secret_verbs = secret_verbs_granted(&rules);
        secret_verbs.sort();
        assert_eq!(secret_verbs, ["create", "delete", "list", "patch"]);
        let binding: rbac::RoleBinding = serde_norway::from_str(
            docs_of_kind(&yaml, "RoleBinding")
                .find(|d| d.contains("name: crucible-dispatch\n"))
                .expect("dispatch RoleBinding"),
        )
        .expect("RoleBinding parses");
        assert_eq!(binding.metadata.namespace.as_deref(), Some("autoresearch"));
        assert_eq!(binding.role_ref.name, "crucible-dispatch");
        let subjects = binding.subjects.expect("subjects");
        assert_eq!(subjects.len(), 1);
        assert_eq!(subjects[0].name, "crucible-controller");
        assert_eq!(subjects[0].namespace.as_deref(), Some("crucible-control"));
    }
}

#[test]
fn the_render_leaves_the_spiffe_socket_to_the_agent_delivery() {
    let with = render_k8s(&k8s_profile(
        r#"sandbox_spiffe_socket = "/run/spire/agent.sock""#,
    ));
    assert_eq!(loop_pod_env(&with, "CRUCIBLE_SANDBOX_SPIFFE_SOCKET"), None);
}

#[test]
fn a_sandbox_namespace_moves_the_sandboxes_and_their_rbac() {
    let default = render_k8s(&k8s_profile(""));
    assert_eq!(
        loop_pod_env(&default, "CRUCIBLE_SANDBOX_NAMESPACE").as_deref(),
        Some("autoresearch")
    );
    assert!(
        !default.contains("kubernetes.io/metadata.name"),
        "{default}"
    );

    let moved = render_k8s(&k8s_profile(r#"sandbox_namespace = "crucible-sandboxes""#));
    assert_eq!(
        loop_pod_env(&moved, "CRUCIBLE_SANDBOX_NAMESPACE").as_deref(),
        Some("crucible-sandboxes")
    );
    let docs: Vec<serde_json::Value> = moved
        .split("\n---\n")
        .map(|d| serde_norway::from_str(d).expect("yaml doc"))
        .collect();
    let named = |kind: &str| {
        docs.iter()
            .find(|d| {
                d["kind"] == kind && d["metadata"]["name"] == "crucible-openshell-gateway-sandbox"
            })
            .unwrap_or_else(|| panic!("no {kind}: {moved}"))
    };
    assert_eq!(named("Role")["metadata"]["namespace"], "crucible-sandboxes");
    let binding = named("RoleBinding");
    assert_eq!(binding["metadata"]["namespace"], "crucible-sandboxes");
    assert_eq!(
        binding["subjects"][0],
        serde_json::json!({"kind": "ServiceAccount", "name": "crucible-openshell-gateway", "namespace": "crucible-sandboxes"})
    );
    assert!(
        docs.iter().any(|d| d["kind"] == "ServiceAccount"
            && d["metadata"]["name"] == "crucible-openshell-gateway"
            && d["metadata"]["namespace"] == "crucible-sandboxes"),
        "{moved}"
    );
    let netpol = docs
        .iter()
        .find(|d| d["kind"] == "NetworkPolicy")
        .expect("netpol");
    assert!(
        !moved.contains("crucible-sandbox-reader"),
        "no readers named, no reader RBAC: {moved}"
    );
    let read = render_k8s(&k8s_profile(
        "sandbox_namespace = \"crucible-sandboxes\"\nsandbox_readers = [\"crucible-control/crucible-controller\"]",
    ));
    let read_docs: Vec<serde_json::Value> = read
        .split("\n---\n")
        .map(|d| serde_norway::from_str(d).expect("yaml doc"))
        .collect();
    let reader = |kind: &str| {
        read_docs
            .iter()
            .find(|d| d["kind"] == kind && d["metadata"]["name"] == "crucible-sandbox-reader")
            .unwrap_or_else(|| panic!("no reader {kind}: {read}"))
    };
    assert_eq!(
        reader("Role")["metadata"]["namespace"],
        "crucible-sandboxes"
    );
    assert_eq!(
        reader("Role")["rules"],
        serde_json::json!([
            {"apiGroups": ["agents.x-k8s.io"], "resources": ["sandboxes"], "verbs": ["get", "list", "patch", "delete"]},
            {"apiGroups": [""], "resources": ["pods"], "verbs": ["get", "list", "create", "delete"]},
            {"apiGroups": [""], "resources": ["pods/finalizers"], "verbs": ["update"]},
            {"apiGroups": [""], "resources": ["services", "secrets"], "verbs": ["list", "create", "delete"]},
            {"apiGroups": ["networking.k8s.io"], "resources": ["networkpolicies"], "verbs": ["list", "create", "delete"]}
        ]),
        "the controller starts and tears down each run's gateway there"
    );
    let loop_services = read_docs
        .iter()
        .find(|d| d["kind"] == "Role" && d["metadata"]["name"] == "crucible-gateway-loop-services")
        .unwrap_or_else(|| panic!("no loop Service Role: {read}"));
    assert_eq!(loop_services["metadata"]["namespace"], "autoresearch");
    assert_eq!(
        loop_services["rules"],
        serde_json::json!([{"apiGroups": [""], "resources": ["services"], "verbs": ["list", "create", "delete"]}])
    );
    assert_eq!(
        reader("RoleBinding")["subjects"][0],
        serde_json::json!({"kind": "ServiceAccount", "name": "crucible-controller", "namespace": "crucible-control"})
    );
    for peer in netpol["spec"]["ingress"][0]["from"]
        .as_array()
        .expect("peers")
    {
        assert_eq!(
            peer["namespaceSelector"]["matchLabels"]["kubernetes.io/metadata.name"],
            "crucible-sandboxes",
            "{peer}"
        );
    }
}

/// The sandbox driver config env vars are projected: namespace, service account, default
/// image, image pull secrets, app armor profile.
#[test]
fn kubernetes_projects_sandbox_driver_config_env() {
    let profile = k8s_profile("");
    let yaml = render_k8s(&profile);
    assert!(
        yaml.contains("name: CRUCIBLE_SANDBOX_NAMESPACE"),
        "sandbox namespace env: {yaml}"
    );
    assert!(
        yaml.contains("name: CRUCIBLE_SANDBOX_SERVICE_ACCOUNT"),
        "sandbox SA env: {yaml}"
    );
    assert!(
        yaml.contains("name: CRUCIBLE_SANDBOX_DEFAULT_IMAGE"),
        "sandbox default image env: {yaml}"
    );
    assert!(
        yaml.contains("name: CRUCIBLE_SANDBOX_IMAGE_PULL_SECRETS"),
        "sandbox pull secrets env: {yaml}"
    );
    assert!(
        !yaml.contains("CRUCIBLE_SANDBOX_APP_ARMOR_PROFILE"),
        "v0.1.2's kubernetes driver has no app_armor_profile key: {yaml}"
    );
    assert!(
        yaml.contains("name: OPENSHELL_SANDBOX_RUNTIME_IMAGE"),
        "sandbox runtime image env: {yaml}"
    );
}

/// `HOST_IP` carries the node IP from the downward API so a profile can point at a node-local
/// collector, and it MUST be emitted before the profile's own `[env]`. kubelet expands `$(VAR)`
/// only against vars defined earlier in the same container and passes an unresolvable reference
/// through as its literal text, so the wrong order yields an endpoint of `http://$(HOST_IP):4317`
/// that fails at the exporter instead of at render.
#[test]
fn host_ip_precedes_the_profile_env_that_expands_it() {
    let profile = k8s_profile(
        r#"
            [env]
            OTEL_EXPORTER_OTLP_ENDPOINT = "http://$(HOST_IP):4317"
        "#,
    );
    let yaml = render_k8s(&profile);

    assert!(
        yaml.contains("fieldPath: status.hostIP"),
        "HOST_IP comes from the downward API: {yaml}"
    );

    let host_ip = yaml
        .find("name: HOST_IP")
        .expect("HOST_IP env on the loop pod");
    let endpoint = yaml
        .find("name: OTEL_EXPORTER_OTLP_ENDPOINT")
        .expect("profile env on the loop pod");
    assert!(
        host_ip < endpoint,
        "HOST_IP must precede the profile env referencing it ({host_ip} vs {endpoint}): {yaml}"
    );
}

/// Every loop-pod span carries `k8s.pod.name`, which is what groups one run's turns while the
/// run is still going (the run span only reaches the backend when it ends). The value
/// interpolates `CRUCIBLE_POD_NAME`/`CRUCIBLE_POD_NAMESPACE`, so both must be defined ahead of
/// it or kubelet passes the reference through as literal text and the backend gets a pod named
/// `$(CRUCIBLE_POD_NAME)`.
#[test]
fn resource_attrs_follow_the_pod_identity_they_interpolate() {
    let yaml = render_k8s(&k8s_profile(""));

    let attrs = yaml
        .find("name: OTEL_RESOURCE_ATTRIBUTES")
        .expect("resource attrs on the loop pod");
    for var in ["CRUCIBLE_POD_NAME", "CRUCIBLE_POD_NAMESPACE"] {
        let defined = yaml
            .find(&format!("name: {var}"))
            .unwrap_or_else(|| panic!("{var} env on the loop pod: {yaml}"));
        assert!(
            defined < attrs,
            "{var} must precede OTEL_RESOURCE_ATTRIBUTES ({defined} vs {attrs}): {yaml}"
        );
    }
    assert!(
        yaml.contains("k8s.pod.name=$(CRUCIBLE_POD_NAME)"),
        "pod name is the grouping key: {yaml}"
    );
}

/// The run-identity stamps the broker's distress page prints. The broker inherits the loop
/// pod's env, so rendering them here is the entire plumbing; the profile's own [env] must
/// still be able to override them, which means they render BEFORE it.
#[test]
fn run_identity_env_renders_before_the_profile_env_that_can_override_it() {
    let profile = k8s_profile(
        r#"
            [env]
            CRUCIBLE_RUN_NAME = "override"
        "#,
    );
    let yaml = render_k8s(&profile);
    for var in [
        "CRUCIBLE_RUN_NAME",
        "CRUCIBLE_ITERATIONS",
        "CRUCIBLE_LOOP_IMAGE",
    ] {
        assert!(
            yaml.contains(&format!("name: {var}")),
            "{var} missing: {yaml}"
        );
    }
    let default = yaml
        .find("name: CRUCIBLE_RUN_NAME")
        .expect("the rendered default");
    let overridden = yaml
        .rfind("name: CRUCIBLE_RUN_NAME")
        .expect("the profile override");
    assert!(
        default < overridden,
        "the profile's value must come last (last one wins): {yaml}"
    );
    assert!(
        yaml.contains("name: CRUCIBLE_ITERATIONS\n      value: '1'"),
        "the iteration cap renders as its own value: {yaml}"
    );
}

/// A profile setting `OTEL_RESOURCE_ATTRIBUTES` itself wins: duplicate env names resolve
/// last-one-wins, and the profile's block is emitted after the default.
#[test]
fn profile_resource_attrs_override_the_default() {
    let profile = k8s_profile(
        r#"
            [env]
            OTEL_RESOURCE_ATTRIBUTES = "deployment.environment=bespoke"
        "#,
    );
    let yaml = render_k8s(&profile);
    let first = yaml
        .find("name: OTEL_RESOURCE_ATTRIBUTES")
        .expect("default resource attrs");
    let last = yaml
        .rfind("name: OTEL_RESOURCE_ATTRIBUTES")
        .expect("profile resource attrs");
    assert!(first < last, "the profile's copy comes last: {yaml}");
    assert!(
        yaml[last..].contains("deployment.environment=bespoke"),
        "the profile's value is the winning one: {yaml}"
    );
}

/// Under kubernetes the Role, RoleBinding, ClusterRole, and ClusterRoleBinding for the
/// sandbox CRD + tokenreviews + nodes are emitted alongside the existing edit RoleBinding.
#[test]
fn kubernetes_emits_sandbox_rbac() {
    let profile = k8s_profile("");
    let yaml = render_k8s(&profile);
    let docs: Vec<&str> = yaml.split("\n---\n").collect();
    // pod + edit RoleBinding + netpol + Role + sandbox RoleBinding + ClusterRole + ClusterRoleBinding
    assert_eq!(docs.len(), 7, "7 docs for kubernetes: {yaml}");

    // The sandbox Role with the CRD verbs.
    let role_doc = docs
        .iter()
        .find(|d| d.contains("kind: Role") && d.contains("sandbox"))
        .expect("sandbox Role doc");
    assert!(
        role_doc.contains("agents.x-k8s.io"),
        "sandbox CRD apiGroup: {role_doc}"
    );
    assert!(role_doc.contains("sandboxes"), "sandboxes resource");
    assert!(
        role_doc.contains("sandboxes/status"),
        "sandboxes/status resource"
    );
    for verb in &[
        "create", "delete", "get", "list", "patch", "update", "watch",
    ] {
        assert!(
            role_doc.contains(&format!("- {verb}")),
            "verb {verb} in sandbox Role: {role_doc}"
        );
    }
    assert!(role_doc.contains("events"), "events resource");
    assert!(role_doc.contains("pods"), "pods resource");
    assert!(
        role_doc.contains("secrets"),
        "secrets resource (the published client-TLS Secret): {role_doc}"
    );
    assert!(
        !role_doc.contains("resourceNames"),
        "the gateway creates a fresh Secret per boot, so no Secret name is pinned: {role_doc}"
    );
    let secrets_create_unscoped = role_doc.split("- apiGroups").any(|rule| {
        rule.contains("secrets") && rule.contains("create") && !rule.contains("resourceNames")
    });
    assert!(
        secrets_create_unscoped,
        "secrets create rule must not carry resourceNames: {role_doc}"
    );

    // The sandbox RoleBinding.
    let sandbox_rb = docs
        .iter()
        .find(|d| {
            d.contains("kind: RoleBinding") && d.contains("sandbox") && d.contains("kind: Role")
        })
        .expect("sandbox RoleBinding doc");
    assert!(
        sandbox_rb.contains("autoresearch-publisher-sandbox"),
        "binding name: {sandbox_rb}"
    );

    // The ClusterRole: tokenreviews + nodes.
    let cr_doc = docs
        .iter()
        .find(|d| d.contains("kind: ClusterRole") && !d.contains("Binding"))
        .expect("ClusterRole doc");
    assert!(
        cr_doc.contains("authentication.k8s.io"),
        "tokenreviews apiGroup: {cr_doc}"
    );
    assert!(cr_doc.contains("tokenreviews"), "tokenreviews resource");
    assert!(
        cr_doc.contains("- create"),
        "tokenreviews create verb: {cr_doc}"
    );
    assert!(cr_doc.contains("nodes"), "nodes resource: {cr_doc}");
    for verb in &["get", "list", "watch"] {
        assert!(
            cr_doc.contains(&format!("- {verb}")),
            "verb {verb} in ClusterRole: {cr_doc}"
        );
    }

    // The ClusterRoleBinding.
    let crb_doc = docs
        .iter()
        .find(|d| d.contains("kind: ClusterRoleBinding"))
        .expect("ClusterRoleBinding doc");
    assert!(
        crb_doc.contains("node-reader"),
        "ClusterRoleBinding name: {crb_doc}"
    );
    assert!(
        crb_doc.contains("autoresearch-publisher"),
        "subject SA: {crb_doc}"
    );
}

fn docs_of_kind<'a>(yaml: &'a str, kind: &str) -> impl Iterator<Item = &'a str> {
    let line = format!("kind: {kind}");
    yaml.split("\n---\n")
        .filter(move |d| d.lines().any(|l| l == line))
}

fn rendered_roles(yaml: &str) -> Vec<rbac::Role> {
    docs_of_kind(yaml, "Role")
        .map(|d| serde_norway::from_str(d).expect("Role parses"))
        .collect()
}

fn secret_verbs_granted(rules: &[rbac::PolicyRule]) -> Vec<String> {
    rules
        .iter()
        .filter(|rule| rule.resources.iter().flatten().any(|res| res == "secrets"))
        .flat_map(|rule| rule.verbs.iter().cloned())
        .collect()
}

/// Every `(apiGroup, resource, resourceNames) -> verbs` grant in one rendered RBAC doc.
fn rbac_grants(rules: &[rbac::PolicyRule]) -> BTreeMap<(String, String, Vec<String>), Vec<String>> {
    let mut grants = BTreeMap::new();
    for rule in rules {
        for group in rule.api_groups.iter().flatten() {
            for resource in rule.resources.iter().flatten() {
                let mut verbs = rule.verbs.clone();
                verbs.sort();
                grants.insert(
                    (
                        group.clone(),
                        resource.clone(),
                        rule.resource_names.clone().unwrap_or_default(),
                    ),
                    verbs,
                );
            }
        }
    }
    grants
}

/// The Role and ClusterRole grant exactly what OpenShell v0.1.2's helm chart grants its
/// gateway in shared mode with `allowDriverConfig`.
#[test]
fn the_sandbox_rbac_matches_the_openshell_chart() {
    let yaml = render_k8s(&k8s_profile(""));
    let docs: Vec<&str> = yaml.split("\n---\n").collect();
    let role: rbac::Role = docs
        .iter()
        .find(|d| d.starts_with("apiVersion: rbac.authorization.k8s.io/v1\nkind: Role\n"))
        .map(|d| serde_norway::from_str(d).expect("Role parses"))
        .expect("Role doc");
    let cluster_role: rbac::ClusterRole = docs
        .iter()
        .find(|d| d.starts_with("apiVersion: rbac.authorization.k8s.io/v1\nkind: ClusterRole\n"))
        .map(|d| serde_norway::from_str(d).expect("ClusterRole parses"))
        .expect("ClusterRole doc");
    let grant = |group: &str, resource: &str, names: &[&str], verbs: &[&str]| {
        let mut verbs: Vec<String> = verbs.iter().map(|v| v.to_string()).collect();
        verbs.sort();
        (
            (
                group.to_string(),
                resource.to_string(),
                names.iter().map(|n| n.to_string()).collect::<Vec<_>>(),
            ),
            verbs,
        )
    };
    let crud = [
        "create", "delete", "get", "list", "patch", "update", "watch",
    ];
    assert_eq!(
        rbac_grants(role.rules.as_deref().unwrap_or_default()),
        BTreeMap::from([
            grant("agents.x-k8s.io", "sandboxes", &[], &crud),
            grant("agents.x-k8s.io", "sandboxes/status", &[], &crud),
            grant("", "events", &[], &["get", "list", "watch"]),
            grant(
                "",
                "pods",
                &[],
                &["create", "delete", "get", "list", "patch", "watch"]
            ),
            grant("", "services", &[], &["create", "get"]),
            grant(
                "networking.k8s.io",
                "networkpolicies",
                &[],
                &["create", "get"]
            ),
            grant("", "persistentvolumeclaims", &[], &["get"]),
            grant("", "secrets", &[], &["create", "delete"]),
            grant("", "configmaps", &[], &["create", "delete", "get"]),
        ])
    );
    assert_eq!(
        rbac_grants(cluster_role.rules.as_deref().unwrap_or_default()),
        BTreeMap::from([
            grant("authentication.k8s.io", "tokenreviews", &[], &["create"]),
            grant("", "nodes", &[], &["get", "list", "watch"]),
            grant("node.k8s.io", "runtimeclasses", &[], &["get"]),
            grant("scheduling.k8s.io", "priorityclasses", &[], &["get"]),
            grant("", "namespaces", &[], &["get"]),
        ])
    );
}

/// The NetworkPolicy under kubernetes allows ingress from sandbox pods (the openshell
/// managed-by label) on the gateway port (17670), OTLP collector port (17671), and each
/// `[mcp]` server's port.
#[test]
fn kubernetes_netpol_allows_sandbox_ingress_on_the_engines_ports() {
    let profile = k8s_profile("");
    let mut manifest = k8s_manifest();
    manifest.mcp.insert(
        "buildit".into(),
        crate::manifest::McpCfg {
            bin: "buildit".into(),
            ..Default::default()
        },
    );
    let yaml = render_k8s_manifest(&manifest, &profile);
    let docs: Vec<&str> = yaml.split("\n---\n").collect();
    let netpol = docs
        .iter()
        .find(|d| d.contains("kind: NetworkPolicy"))
        .expect("netpol doc");

    // Ingress rules exist (under podman there are none).
    assert!(
        netpol.contains("ingress:"),
        "kubernetes netpol has ingress rules: {netpol}"
    );
    // The selector uses the openshell managed-by label.
    assert!(
        netpol.contains("openshell.ai/managed-by: openshell"),
        "sandbox podSelector: {netpol}"
    );
    assert!(
        netpol.contains("port: 17670"),
        "gateway port in netpol: {netpol}"
    );
    assert!(
        netpol.contains("port: 17671"),
        "otel collector port in netpol: {netpol}"
    );
    assert!(
        netpol.contains("port: 8850"),
        "mcp port in netpol: {netpol}"
    );
    assert!(
        !netpol.contains("port: 8848"),
        "no buildit port without [buildit]: {netpol}"
    );
    let with_buildit = k8s_profile("[buildit]\nnamespace = \"crucible-builds\"\n");
    let yaml = render_k8s_manifest(&manifest, &with_buildit);
    let docs: Vec<serde_json::Value> = serde_norway::Deserializer::from_str(&yaml)
        .map(|d| <serde_json::Value as serde::Deserialize>::deserialize(d).unwrap())
        .collect();
    let named = |kind: &str| {
        docs.iter()
            .find(|d| {
                d["kind"] == kind && d["metadata"]["name"] == "autoresearch-publisher-buildit"
            })
            .unwrap_or_else(|| panic!("a buildit {kind}: {yaml}"))
    };
    let role = named("Role");
    assert_eq!(
        role["metadata"]["namespace"], "crucible-builds",
        "builder pod rights never land in the loop namespace"
    );
    assert_eq!(
        role["rules"],
        serde_json::json!([
            {"apiGroups": ["batch"], "resources": ["jobs"], "verbs": ["create", "delete", "get", "list", "patch", "watch"]},
            {"apiGroups": [""], "resources": ["secrets"], "verbs": ["create"]},
            {"apiGroups": [""], "resources": ["pods"], "verbs": ["get", "list", "watch"]},
            {"apiGroups": [""], "resources": ["pods/log"], "verbs": ["get"]},
        ])
    );
    let images = |suffix: &str| {
        docs.iter()
            .find(|d| {
                d["kind"] == "RoleBinding"
                    && d["metadata"]["name"]
                        == format!("autoresearch-publisher-buildit-image-{suffix}").as_str()
            })
            .unwrap_or_else(|| panic!("the image {suffix} binding: {yaml}"))
    };
    assert_eq!(
        images("builders")["roleRef"]["name"],
        "system:image-builder"
    );
    assert_eq!(images("builders")["subjects"][0]["name"], "default");
    assert_eq!(
        images("builders")["subjects"][0]["namespace"],
        "crucible-builds"
    );
    assert_eq!(images("pullers")["roleRef"]["name"], "system:image-puller");
    assert_eq!(
        images("pullers")["subjects"][0]["name"],
        "system:serviceaccounts"
    );
    let binding = named("RoleBinding");
    assert_eq!(binding["metadata"]["namespace"], "crucible-builds");
    assert_eq!(binding["roleRef"]["kind"], "Role");
    assert_eq!(binding["subjects"][0]["name"], "autoresearch-publisher");
    assert_eq!(binding["subjects"][0]["namespace"], "autoresearch");
    assert!(
        !render_k8s_manifest(&manifest, &k8s_profile("")).contains("-buildit"),
        "no buildit rights without [buildit]"
    );
    assert!(
        !yaml.contains("crucible-buildit-reaper"),
        "no reaper grant without sandbox_readers"
    );
    let with_readers = k8s_profile(
        "sandbox_readers = [\"crucible-control/crucible-controller\"]\n\
             [buildit]\nnamespace = \"crucible-builds\"\n",
    );
    let reaper_yaml = render_k8s_manifest(&manifest, &with_readers);
    let reaper_docs: Vec<serde_json::Value> = serde_norway::Deserializer::from_str(&reaper_yaml)
        .map(|d| <serde_json::Value as serde::Deserialize>::deserialize(d).unwrap())
        .collect();
    let reaper_role = reaper_docs
        .iter()
        .find(|d| d["kind"] == "Role" && d["metadata"]["name"] == "crucible-buildit-reaper")
        .unwrap_or_else(|| panic!("buildit reaper Role: {reaper_yaml}"));
    assert_eq!(reaper_role["metadata"]["namespace"], "crucible-builds");
    assert_eq!(
        reaper_role["rules"],
        serde_json::json!([
            {"apiGroups": ["batch"], "resources": ["jobs"], "verbs": ["list", "delete"]},
        ])
    );
    let reaper_binding = reaper_docs
        .iter()
        .find(|d| d["kind"] == "RoleBinding" && d["metadata"]["name"] == "crucible-buildit-reaper")
        .unwrap_or_else(|| panic!("buildit reaper RoleBinding: {reaper_yaml}"));
    assert_eq!(reaper_binding["metadata"]["namespace"], "crucible-builds");
    assert_eq!(reaper_binding["subjects"][0]["name"], "crucible-controller");
    assert_eq!(
        reaper_binding["subjects"][0]["namespace"],
        "crucible-control"
    );
    let builders = docs
        .iter()
        .find(|d| d["kind"] == "NetworkPolicy" && d["metadata"]["name"] == BUILDER_NETPOL)
        .unwrap_or_else(|| panic!("the builder pods' NetworkPolicy: {yaml}"));
    assert_eq!(builders["metadata"]["namespace"], "crucible-builds");
    assert_eq!(
        builders["spec"]["podSelector"]["matchLabels"]["buildit.dev/managed-by"],
        "mcp"
    );
    assert_eq!(
        builders["spec"]["policyTypes"],
        serde_json::json!(["Ingress", "Egress"])
    );
    assert!(
        builders["spec"].get("ingress").is_none(),
        "no ingress at all"
    );
    let egress = builders["spec"]["egress"].as_array().unwrap();
    assert_eq!(egress[0].get("to"), None, "DNS anywhere");
    assert_eq!(
        egress[1],
        serde_json::json!({
            "ports": [{"port": 5000, "protocol": "TCP"}],
            "to": [{"namespaceSelector": {"matchLabels": {
                "kubernetes.io/metadata.name": "openshift-image-registry"
            }}}]
        }),
        "the cluster's image registry, which builds push to"
    );
    assert_eq!(
        egress[2]["to"][0]["ipBlock"]["cidr"], "0.0.0.0/0",
        "by default, TCP 443 anywhere"
    );
    assert_eq!(
        egress[2]["ports"],
        serde_json::json!([{"port": 443, "protocol": "TCP"}])
    );
    let narrowed = render_k8s_manifest(
        &manifest,
        &k8s_profile(
            "[buildit]\nnamespace = \"crucible-builds\"\n\
                 egress = [{ cidr = \"203.0.113.0/24\", except = [\"203.0.113.8/29\"] }]\n",
        ),
    );
    let narrowed: serde_json::Value = serde_norway::Deserializer::from_str(&narrowed)
        .map(|d| <serde_json::Value as serde::Deserialize>::deserialize(d).unwrap())
        .find(|d| d["metadata"]["name"] == BUILDER_NETPOL)
        .unwrap();
    assert_eq!(
        narrowed["spec"]["egress"][2]["to"][0]["ipBlock"],
        serde_json::json!({"cidr": "203.0.113.0/24", "except": ["203.0.113.8/29"]})
    );
    assert_eq!(narrowed["spec"]["egress"].as_array().unwrap().len(), 3);
    let netpol = yaml
        .split("\n---\n")
        .find(|d| d.contains("kind: NetworkPolicy"))
        .expect("netpol doc");
    assert!(netpol.contains("port: 8848"), "buildit port: {netpol}");
    // policyTypes still declares Ingress.
    assert!(netpol.contains("- Ingress"), "policyTypes: {netpol}");
    // No Egress lockdown.
    assert!(!netpol.contains("- Egress"), "no egress: {netpol}");
}

/// With `[buildit.cache]` and any writers, the loop pod mounts the token Secret, optional since a
/// cluster without the cache has none; builder pods may reach the cache either way. A run
/// learns the cache itself from its buildit site, not the pod.
#[test]
fn a_cluster_that_gives_loop_pods_an_svid_mounts_the_workload_api() {
    let manifest = k8s_manifest();
    let pod = |profile: &DeployProfile| -> serde_json::Value {
        let yaml = render_k8s_manifest(&manifest, profile);
        serde_norway::Deserializer::from_str(&yaml)
            .map(|d| <serde_json::Value as serde::Deserialize>::deserialize(d).unwrap())
            .find(|d| d["kind"] == "Pod")
            .unwrap()
    };
    let named = |items: &serde_json::Value, name: &str| -> Option<serde_json::Value> {
        items
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["name"] == name)
            .cloned()
    };
    let socket_env = crucible_contract::task_servers::ENV_LOOP_SPIFFE_SOCKET;

    let mut profile = k8s_profile("");
    let plain = pod(&profile);
    assert!(named(&plain["spec"]["volumes"], "spiffe-workload-api").is_none());
    assert!(named(&plain["spec"]["containers"][0]["env"], socket_env).is_none());

    profile.cluster.loop_svid = true;
    let with = pod(&profile);
    assert_eq!(
        named(&with["spec"]["volumes"], "spiffe-workload-api").unwrap()["csi"],
        serde_json::json!({"driver": "csi.spiffe.io", "readOnly": true})
    );
    let container = &with["spec"]["containers"][0];
    let mount = named(&container["volumeMounts"], "spiffe-workload-api").unwrap();
    assert_eq!(mount["mountPath"], "/spiffe-workload-api");
    assert_eq!(mount["readOnly"], true);
    assert_eq!(
        named(&container["env"], socket_env).unwrap()["value"],
        "/spiffe-workload-api/spire-agent.sock"
    );

    profile.cluster.sandbox_spiffe_socket = Some("/run/spire/agent.sock".into());
    let moved = pod(&profile);
    let container = &moved["spec"]["containers"][0];
    assert_eq!(
        named(&container["volumeMounts"], "spiffe-workload-api").unwrap()["mountPath"],
        "/run/spire"
    );
    assert_eq!(
        named(&container["env"], socket_env).unwrap()["value"],
        "/run/spire/agent.sock"
    );
}

#[test]
fn loop_svid_clusters_and_tunnel_trust_domains_apply_only_to_matching_clusters() {
    let manifest = k8s_manifest();
    let profile = k8s_profile(
        "[kueue]\nclusters = [\"pirate\", \"pirate2\"]\nworkload_namespaces = [\"crucible-kueue-e2e\"]\ntunnel_trust_domains = { pirate = \"pirate.crucible\" }\n",
    );
    let mut profile = profile;
    profile.cluster.loop_svid_clusters = vec!["pirate".into()];

    let render_for = |cluster: &str| -> serde_json::Value {
        let dir = std::path::Path::new("/opt/crucible/domains/alpha");
        let input = RenderInput::from_manifest(&manifest, "alpha").expect("render input");
        let opts = RenderOpts {
            cluster: Some(cluster.into()),
            ..RenderOpts::default()
        };
        let yaml = render(input, dir, "crucible.toml", &profile, &opts).expect("render");
        let docs: Vec<serde_json::Value> = serde_norway::Deserializer::from_str(&yaml)
            .map(|d| <serde_json::Value as serde::Deserialize>::deserialize(d).unwrap())
            .collect();
        docs.into_iter().find(|d| d["kind"] == "Pod").unwrap()
    };
    let named = |arr: &serde_json::Value, name: &str| -> Option<serde_json::Value> {
        arr.as_array()
            .and_then(|items| items.iter().find(|i| i["name"] == name).cloned())
    };
    let socket_env = crucible_contract::task_servers::ENV_LOOP_SPIFFE_SOCKET;
    let td_env = crate::openshell::kueue_tunnel::ENV_TUNNEL_TRUST_DOMAIN;

    let pirate = render_for("pirate");
    assert!(named(&pirate["spec"]["volumes"], "spiffe-workload-api").is_some());
    assert_eq!(
        named(&pirate["spec"]["containers"][0]["env"], socket_env).unwrap()["value"],
        "/spiffe-workload-api/spire-agent.sock"
    );
    assert_eq!(
        named(&pirate["spec"]["containers"][0]["env"], td_env).unwrap()["value"],
        "pirate.crucible"
    );

    let pirate2 = render_for("pirate2");
    assert!(named(&pirate2["spec"]["volumes"], "spiffe-workload-api").is_none());
    assert!(named(&pirate2["spec"]["containers"][0]["env"], socket_env).is_none());
    assert!(named(&pirate2["spec"]["containers"][0]["env"], td_env).is_none());
}

#[test]
fn the_shared_buildit_cache_s_token_and_port_reach_the_loop_and_builder_pods() {
    let manifest = k8s_manifest();
    let docs = |extra: &str| -> Vec<serde_json::Value> {
        let profile = k8s_profile(&format!(
            "[buildit]\nnamespace = \"crucible-builds\"\n{extra}"
        ));
        let yaml = render_k8s_manifest(&manifest, &profile);
        serde_norway::Deserializer::from_str(&yaml)
            .map(|d| <serde_json::Value as serde::Deserialize>::deserialize(d).unwrap())
            .collect()
    };
    let pod = |docs: &[serde_json::Value]| -> serde_json::Value {
        docs.iter().find(|d| d["kind"] == "Pod").unwrap().clone()
    };
    let mounted = |docs: &[serde_json::Value]| -> bool {
        let pod = pod(docs);
        let mounts = pod["spec"]["containers"][0]["volumeMounts"]
            .as_array()
            .unwrap();
        let volumes = pod["spec"]["volumes"].as_array().unwrap();
        let mount = mounts.iter().find(|m| m["name"] == "buildit-cache-token");
        let volume = volumes.iter().find(|v| v["name"] == "buildit-cache-token");
        if let (Some(m), Some(v)) = (mount, volume) {
            assert_eq!(m["mountPath"], "/etc/buildit-cache");
            assert_eq!(m["readOnly"], true);
            assert_eq!(
                v["secret"],
                serde_json::json!({
                    "secretName": "buildit-cache-token",
                    "items": [{"key": "token", "path": "token"}],
                    "optional": true
                })
            );
        }
        assert_eq!(mount.is_some(), volume.is_some());
        mount.is_some()
    };
    let no_cache_env = |docs: &[serde_json::Value]| {
        let env = pod(docs)["spec"]["containers"][0]["env"].clone();
        let names: Vec<&str> = env
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e["name"].as_str())
            .collect();
        assert!(
            !names.iter().any(|n| n.starts_with("MCP_CACHE")),
            "{names:?}"
        );
    };
    let builder_egress = |docs: &[serde_json::Value]| -> Vec<serde_json::Value> {
        let netpol = docs
            .iter()
            .find(|d| d["metadata"]["name"] == BUILDER_NETPOL && d["kind"] == "NetworkPolicy")
            .unwrap();
        netpol["spec"]["egress"].as_array().unwrap().clone()
    };
    let none = docs("");
    let unshared = builder_egress(&none);

    let writes = docs("[buildit.cache]\ntoken_secret = \"buildit-cache-token\"\n");
    assert!(mounted(&writes));
    no_cache_env(&writes);
    let egress = builder_egress(&writes);
    assert_eq!(egress[..unshared.len()], unshared[..]);
    assert_eq!(egress.len(), unshared.len() + 1);
    assert_eq!(
        egress[unshared.len()],
        serde_json::json!({
            "ports": [{"port": 8850, "protocol": "TCP"}],
            "to": [{
                "namespaceSelector": {"matchLabels": {"kubernetes.io/metadata.name": "autoresearch"}},
                "podSelector": {"matchLabels": {"app.kubernetes.io/name": "buildit-cache"}}
            }]
        })
    );

    let reads =
        docs("[buildit.cache]\ntoken_secret = \"buildit-cache-token\"\nwriters = \"none\"\n");
    assert!(
        mounted(&reads),
        "buildit uploads contexts and archives results even when builds only read"
    );
    assert_eq!(
        builder_egress(&reads),
        egress,
        "readers reach the cache too"
    );

    assert!(!mounted(&none));
    no_cache_env(&none);
    assert!(!unshared.iter().any(|r| r["ports"][0]["port"] == 8850));
}

/// With `[buildit] image`, an init container copies that image's `buildit` into an emptyDir the
/// loop container mounts read-only and puts first on its PATH; without it, none of that.
#[test]
fn a_pinned_buildit_image_puts_its_binary_first_on_the_loop_container_s_path() {
    let manifest = k8s_manifest();
    let pod = |extra: &str| -> serde_json::Value {
        let profile = k8s_profile(&format!(
            "[buildit]\nnamespace = \"crucible-builds\"\n{extra}"
        ));
        serde_norway::Deserializer::from_str(&render_k8s_manifest(&manifest, &profile))
            .map(|d| <serde_json::Value as serde::Deserialize>::deserialize(d).unwrap())
            .find(|d| d["kind"] == "Pod")
            .unwrap()
    };
    let named = |list: &serde_json::Value, name: &str| -> Option<serde_json::Value> {
        list.as_array()?.iter().find(|i| i["name"] == name).cloned()
    };

    let spec = pod("image = \"ghcr.io/example/crucible-buildit@sha256:abc\"\n")["spec"].clone();
    let init = named(&spec["initContainers"], "buildit-bin").expect("the buildit-bin init");
    assert_eq!(init["image"], "ghcr.io/example/crucible-buildit@sha256:abc");
    assert_eq!(init["imagePullPolicy"], "IfNotPresent");
    let floating = pod("image = \"ghcr.io/example/crucible-buildit:stable\"\n")["spec"].clone();
    let init_by_tag = named(&floating["initContainers"], "buildit-bin").unwrap();
    assert_eq!(
        init_by_tag["image"],
        "ghcr.io/example/crucible-buildit:stable"
    );
    assert_eq!(
        init_by_tag["imagePullPolicy"], "Always",
        "a moved tag reaches a node that holds the old image"
    );
    assert_eq!(
        init["command"],
        serde_json::json!([
            "cp",
            "/usr/local/bin/buildit",
            "/opt/crucible/buildit/bin/buildit"
        ])
    );
    assert_eq!(
        init["volumeMounts"],
        serde_json::json!([{"name": "buildit-bin", "mountPath": "/opt/crucible/buildit/bin"}])
    );
    assert_eq!(
        named(&spec["volumes"], "buildit-bin").expect("the volume")["emptyDir"],
        serde_json::json!({})
    );
    let main = &spec["containers"][0];
    let mount = named(&main["volumeMounts"], "buildit-bin").expect("the loop mount");
    assert_eq!(mount["mountPath"], BUILDIT_BIN_DIR);
    assert_eq!(mount["readOnly"], true);
    let script = main["args"][0].as_str().unwrap().to_string();

    let spec = pod("")["spec"].clone();
    assert!(named(&spec["initContainers"], "buildit-bin").is_none());
    assert!(named(&spec["volumes"], "buildit-bin").is_none());
    assert!(named(&spec["containers"][0]["volumeMounts"], "buildit-bin").is_none());
    let unpinned = spec["containers"][0]["args"][0].as_str().unwrap();
    assert_eq!(
        script,
        format!("export PATH=\"/opt/crucible/buildit/bin:$PATH\"\n{unpinned}")
    );
    assert!(!unpinned.contains(BUILDIT_BIN_DIR));
}

/// With `[buildit]`, the builder namespace gets the admission policy buildit ships, bound to
/// that namespace alone; without it, no policy.
#[test]
fn builder_pods_are_admitted_by_buildits_policy_in_its_namespace_only() {
    let manifest = k8s_manifest();
    let yaml = render_k8s_manifest(
        &manifest,
        &k8s_profile("[buildit]\nnamespace = \"crucible-builds\"\n"),
    );
    let docs: Vec<serde_json::Value> = serde_norway::Deserializer::from_str(&yaml)
        .map(|d| <serde_json::Value as serde::Deserialize>::deserialize(d).unwrap())
        .collect();
    let kind = |k: &str| {
        docs.iter()
            .find(|d| d["kind"] == k)
            .unwrap_or_else(|| panic!("no {k}: {yaml}"))
    };
    let policy = kind("ValidatingAdmissionPolicy");
    let shipped: serde_json::Value = serde_norway::from_str(BUILDER_ADMISSION_POLICY).unwrap();
    assert_eq!(
        policy["metadata"]["name"],
        "crucible-builds-buildit-builders"
    );
    assert_eq!(
        policy["spec"], shipped["spec"],
        "buildit's policy, unchanged"
    );
    assert_eq!(policy["spec"]["failurePolicy"], "Fail");
    let binding = kind("ValidatingAdmissionPolicyBinding");
    assert_eq!(
        binding["metadata"]["name"],
        "crucible-builds-buildit-builders"
    );
    assert_eq!(
        binding["spec"],
        serde_json::json!({
            "policyName": "crucible-builds-buildit-builders",
            "validationActions": ["Deny"],
            "matchResources": {"namespaceSelector": {"matchLabels": {
                "kubernetes.io/metadata.name": "crucible-builds"}}},
        })
    );
    assert!(
        !render_k8s_manifest(&manifest, &k8s_profile("")).contains("ValidatingAdmissionPolicy"),
        "no policy without [buildit]"
    );
    let quota = kind("ResourceQuota");
    assert_eq!(quota["metadata"]["namespace"], "crucible-builds");
    assert_eq!(
        quota["spec"]["hard"],
        serde_json::json!({"pods": "16", "requests.amd.com/gpu": "0", "requests.nvidia.com/gpu": "0"}),
        "a few pods and no GPUs by default"
    );
    let sized = render_k8s_manifest(
        &manifest,
        &k8s_profile(
            "[buildit]\nnamespace = \"crucible-builds\"\n\
                 quota = { pods = \"4\" }\n",
        ),
    );
    let sized: serde_json::Value = serde_norway::Deserializer::from_str(&sized)
        .map(|d| <serde_json::Value as serde::Deserialize>::deserialize(d).unwrap())
        .find(|d| d["kind"] == "ResourceQuota")
        .unwrap();
    assert_eq!(sized["spec"]["hard"], serde_json::json!({"pods": "4"}));
}

/// Under podman the render is byte-identical to before: no `--compute-driver` flag, no
/// downward-API pod IP env, no sandbox RBAC, and the netpol is pure deny-all with no
/// ingress rules.
/// The sandbox-read role ALONE projects the sts-audience token and the gateway env, a
/// profile can grant sandbox S3 reads without publish-on-keep.
#[test]
fn sandbox_role_alone_projects_token_and_gateway_env() {
    let profile: DeployProfile = toml::from_str(
        r#"
            [cluster]
            loop_namespace = "autoresearch"
            rig_namespace = "rig"
            service_account = "autoresearch-publisher"
            supervisor_image = "registry.example.com/openshell-supervisor:latest"
            aws_sandbox_role_arn = "arn:aws:iam::1:role/sandbox-ro"
            [image]
            loop = "registry.example.com/crucible-loop:latest"
            pull_secret = "quay-pull"
        "#,
    )
    .expect("profile parses");
    let yaml = render_loop_pod(&profile);
    assert!(yaml.contains("name: CRUCIBLE_AWS_SANDBOX_ROLE_ARN"));
    assert!(yaml.contains("value: arn:aws:iam::1:role/sandbox-ro"));
    assert!(
        !yaml.contains("CRUCIBLE_AWS_SANDBOX_TOKEN_FILE"),
        "the gateway reads the token from its own AWS_WEB_IDENTITY_TOKEN_FILE"
    );
    assert!(yaml.contains("mountPath: /var/run/secrets/aws"), "{yaml}");
    assert!(
        yaml.contains("audience: sts.amazonaws.com"),
        "sts token projected without aws_role_arn: {yaml}"
    );
    assert!(
        !yaml.contains("name: AWS_ROLE_ARN"),
        "publisher role env absent when only the sandbox role is set"
    );
}

#[test]
fn podman_render_unchanged_by_kubernetes_code() {
    let profile: DeployProfile = toml::from_str(
        r#"
            [cluster]
            loop_namespace = "autoresearch"
            rig_namespace = "rig"
            service_account = "autoresearch-publisher"
            supervisor_image = "registry.example.com/openshell-supervisor:latest"
            [image]
            loop = "registry.example.com/crucible-loop:latest"
            pull_secret = "quay-pull"
        "#,
    )
    .expect("profile parses");
    let yaml = render_loop_pod(&profile);
    let docs: Vec<&str> = yaml.split("\n---\n").collect();

    // Nested rootless podman still needs the privileged outer pod.
    assert!(yaml.contains("privileged: true"));
    // Still 3 docs (pod + rbac + netpol), no sandbox RBAC.
    assert_eq!(docs.len(), 3, "podman is still 3 docs: {yaml}");
    // No --compute-driver flag in the wrapper (podman is default).
    assert!(
        !yaml.contains("--compute-driver"),
        "no compute-driver flag under podman: {yaml}"
    );
    // No downward-API pod IP env.
    assert!(
        !yaml.contains("CRUCIBLE_POD_IP"),
        "no pod IP env under podman"
    );
    // No sandbox driver config env.
    assert!(
        !yaml.contains("CRUCIBLE_SANDBOX_NAMESPACE"),
        "no sandbox namespace env under podman"
    );
    // The netpol is pure deny-all: no ingress rules.
    assert!(
        !docs[2].contains("ingress:"),
        "no ingress rules under podman: {}",
        docs[2]
    );
    // No sandbox RBAC objects.
    assert!(
        !yaml.contains("kind: ClusterRoleBinding"),
        "no ClusterRoleBinding under podman"
    );
    assert!(
        !yaml.contains("agents.x-k8s.io"),
        "no sandbox CRD apiGroup under podman"
    );
}

/// The emitted `[openshell.drivers.kubernetes]` table round-trips as TOML and only carries
/// field names accepted by the real `KubernetesComputeConfig` (which uses
/// `deny_unknown_fields`).
#[test]
fn kubernetes_driver_config_round_trips_as_valid_toml() {
    use crate::openshell::gateway::{
        DriverImages, KubernetesDriverConfig, UPSTREAM_KUBERNETES_COMPUTE_CONFIG_FIELDS,
    };

    let mut cfg = KubernetesDriverConfig::new(&DriverImages {
        supervisor: Some("registry.example.com/supervisor:latest".to_string()),
        sandbox_runtime: Some("registry.example.com/sandbox:latest".to_string()),
    });
    cfg.namespace = Some("autoresearch".to_string());
    cfg.service_account_name = Some("autoresearch-publisher".to_string());
    cfg.default_image = Some("registry.example.com/alpha-sandbox:latest".to_string());
    cfg.image_pull_secrets = vec!["quay-pull".to_string()];
    cfg.host_gateway_ip = Some(std::net::IpAddr::from([10, 0, 0, 1]));

    let toml_str = toml::to_string(&cfg).expect("serialize to TOML");
    let table: toml::map::Map<String, toml::Value> =
        toml::from_str(&toml_str).expect("re-parse as TOML table");

    for key in table.keys() {
        assert!(
            UPSTREAM_KUBERNETES_COMPUTE_CONFIG_FIELDS.contains(&key.as_str()),
            "emitted field `{key}` is not in KubernetesComputeConfig (deny_unknown_fields \
                 would reject it)"
        );
    }

    assert_eq!(table["allow_driver_config"].as_bool(), Some(true));
    assert_eq!(
        table["sandbox_runtime_image"].as_str(),
        Some("registry.example.com/sandbox:latest")
    );
    assert_eq!(table["namespace"].as_str(), Some("autoresearch"));
    assert_eq!(table["host_gateway_ip"].as_str(), Some("10.0.0.1"));
}

/// `sandbox_driver = "kubernetes"` parses in a profile, default is still podman.
#[test]
fn profile_sandbox_driver_parses() {
    let podman_profile: DeployProfile = toml::from_str(
        r#"
            [cluster]
            loop_namespace = "autoresearch"
            rig_namespace = "rig"
            service_account = "sa"
            supervisor_image = "img"
            [image]
            loop = "loop"
            pull_secret = "pull"
        "#,
    )
    .expect("podman profile");
    assert_eq!(
        podman_profile.cluster.sandbox_driver(),
        ComputeDriver::Podman,
        "default is podman"
    );

    let k8s_profile: DeployProfile = toml::from_str(
        r#"
            [cluster]
            loop_namespace = "autoresearch"
            rig_namespace = "rig"
            service_account = "sa"
            supervisor_image = "img"
            sandbox_driver = "kubernetes"
            [image]
            loop = "loop"
            pull_secret = "pull"
        "#,
    )
    .expect("k8s profile");
    assert_eq!(
        k8s_profile.cluster.sandbox_driver(),
        ComputeDriver::Kubernetes,
    );
}

/// The `imagePullSecrets` flows into the sandbox driver config env when the profile names
/// a pull_authfile secret. Smoke-tests the image-pull path end to end.
#[test]
fn kubernetes_image_pull_secrets_reaches_driver_config() {
    let profile = k8s_profile("");
    let yaml = render_k8s(&profile);
    // The pull secret name reaches the sandbox config env.
    assert!(
        yaml.contains("name: CRUCIBLE_SANDBOX_IMAGE_PULL_SECRETS"),
        "image pull secrets env projected"
    );
    assert!(
        yaml.contains("value: quay-pull"),
        "the pull secret name is the value: {yaml}"
    );
}

/// `imagePullSecrets` must name a `kubernetes.io/dockerconfigjson` secret. `[secrets].pull_authfile`
/// is an Opaque `auth.json` for the nested podman; handing it to the kubelet is an ImagePullBackOff.
/// A real profile sets BOTH keys to different names, which is why the fixture does too.
#[test]
fn kubernetes_pull_secret_is_the_dockerconfigjson_not_the_authfile() {
    let profile = k8s_profile("");
    assert_eq!(
        profile.secrets.pull_authfile.as_deref(),
        Some("quay-authfile")
    );
    let yaml = render_k8s(&profile);
    let env_line = yaml
        .lines()
        .skip_while(|l| !l.contains("name: CRUCIBLE_SANDBOX_IMAGE_PULL_SECRETS"))
        .nth(1)
        .unwrap_or_default()
        .to_string();
    assert!(
        env_line.contains("quay-pull"),
        "sandbox imagePullSecrets must be the dockerconfigjson secret, got: {env_line}"
    );
    assert!(
        !env_line.contains("quay-authfile"),
        "the Opaque authfile must never be used as an imagePullSecret: {env_line}"
    );
}

/// A judge-free playbook pack, the shape the packs in `examples/` actually take: no `[deploy]`
/// block (a playbook builds and deploys nothing) and no `[judge]`. `[workflow] type` is here
/// only to keep the fixture honest, the renderer is told the mode by `RenderOpts::playbook`.
fn playbook_manifest() -> Manifest {
    toml::from_str(
        r#"
            [repo]
            path = "."
            [agent]
            backend = "openshell"
            goal = "draft the roundup"
            sandbox_image = "registry.example.com/alpha-sandbox:latest"
            [workflow]
            type = "playbook"
            file = "workflow.star"
        "#,
    )
    .expect("playbook manifest parses")
}

/// The other shape the controller admits in Pod mode: a `command`-backend pack, which declares
/// no sandbox image because no task runs sandboxed.
fn sandboxless_playbook_manifest() -> Manifest {
    toml::from_str(
        r#"
            [repo]
            path = "."
            [agent]
            backend = "command"
            agent_cmd = "./role.sh"
            goal = "draft the roundup"
            [workflow]
            type = "playbook"
            file = "workflow.star"
        "#,
    )
    .expect("playbook manifest parses")
}

fn playbook_launch() -> PlaybookLaunch {
    PlaybookLaunch {
        max_time: "30m".parse().expect("30m is a duration"),
        max_cost: 4.5,
        params: BTreeMap::from([
            ("topic".to_string(), "attention sinks".to_string()),
            ("depth".to_string(), "--deep".to_string()),
        ]),
        rerun: None,
        variant: None,
        interactive_mux: None,
    }
}

#[test]
fn interactive_playbook_emits_mux_flags_and_non_interactive_omits_them() {
    let plain = render_playbook(&k8s_profile(""), playbook_launch());
    assert!(!plain.contains("--interactive"), "{plain}");

    let forced_rex = render_playbook(
        &k8s_profile(""),
        PlaybookLaunch {
            interactive_mux: Some(InteractiveMux::Rex { port: 7297 }),
            ..playbook_launch()
        },
    );
    assert!(
        forced_rex.contains("--interactive --mux rex --rex-port 7297"),
        "{forced_rex}"
    );

    let forced_tmux = render_playbook(
        &k8s_profile(""),
        PlaybookLaunch {
            interactive_mux: Some(InteractiveMux::Tmux),
            ..playbook_launch()
        },
    );
    assert!(
        forced_tmux.contains("--interactive --mux tmux"),
        "{forced_tmux}"
    );
    assert!(!forced_tmux.contains("--rex-port"), "{forced_tmux}");

    let manifest = playbook_manifest();
    let mut input = RenderInput::from_playbook_manifest(&manifest, "alpha");
    input.interactive_playbook = true;
    let auto = render(
        input,
        Path::new("/tmp/alpha"),
        "crucible.toml",
        &k8s_profile(""),
        &RenderOpts {
            playbook: Some(playbook_launch()),
            ..RenderOpts::default()
        },
    )
    .expect("interactive playbook renders");
    assert!(auto.contains("--interactive --mux tmux"), "{auto}");
}

fn render_playbook(profile: &DeployProfile, playbook: PlaybookLaunch) -> String {
    render_playbook_manifest(&playbook_manifest(), profile, playbook)
}

fn render_playbook_manifest(
    manifest: &Manifest,
    profile: &DeployProfile,
    playbook: PlaybookLaunch,
) -> String {
    let input = RenderInput::from_playbook_manifest(manifest, "alpha");
    render(
        input,
        std::path::Path::new("/opt/crucible/domains/alpha"),
        "crucible.toml",
        profile,
        &RenderOpts {
            iterations: 1,
            max_cost: 0.0,
            digests: None,
            pr_repo: None,
            pack: None,
            clusters_file: None,
            harness: None,
            model: None,
            playbook: Some(playbook),
            platform: None,
            cluster: None,
        },
    )
    .expect("render")
}

/// The compute driver is a substrate fact the pod cannot infer. Without it the plan runner
/// takes clap's podman default, hunts for a socket no work pod has, and the first agent task
/// dies on transport retries.
#[test]
fn playbook_wrapper_passes_the_compute_driver() {
    let yaml = render_playbook(&k8s_profile(""), playbook_launch());
    assert!(
        yaml.contains("crucible plan run --manifest")
            && yaml.contains("--compute-driver=kubernetes"),
        "a kubernetes render must tell the plan runner which driver to use: {yaml}"
    );
}

/// A run-level harness/model reaches the playbook wrapper the same way it reaches the loop's:
/// as `plan run` flags, ahead of the params so a param value can never read as one.
#[test]
fn playbook_wrapper_emits_harness_and_model_flags_when_set() {
    let manifest = playbook_manifest();
    let render_with = |harness: Option<crate::knobs::Harness>, model: Option<&str>| {
        let input = RenderInput::from_playbook_manifest(&manifest, "alpha");
        render(
            input,
            std::path::Path::new("/opt/crucible/domains/alpha"),
            "crucible.toml",
            &k8s_profile(""),
            &RenderOpts {
                iterations: 1,
                max_cost: 0.0,
                digests: None,
                pr_repo: None,
                pack: None,
                clusters_file: None,
                harness,
                model: model.map(str::to_string),
                playbook: Some(playbook_launch()),
                platform: None,
                cluster: None,
            },
        )
        .expect("render")
    };
    let set = render_with(Some(crate::knobs::Harness::Codex), Some("gpt-5.6-luna"));
    assert!(
        set.contains("--compute-driver=kubernetes --harness=codex --model=gpt-5.6-luna --param"),
        "{set}"
    );
    let unset = render_with(None, None);
    assert!(!unset.contains("--harness"), "no harness, no flag: {unset}");
    assert!(!unset.contains("--model"), "no model, no flag: {unset}");
}

/// The whole point: a playbook pod runs the plan runner, not the agent loop. Every loop-only
/// flag `plan run` would reject as an unexpected argument is absent.
#[test]
fn playbook_render_runs_plan_run_not_the_loop() {
    let yaml = render_playbook(&k8s_profile(""), playbook_launch());
    assert!(
        yaml.contains(r#"crucible plan run --manifest "$D/crucible.toml""#),
        "{yaml}"
    );
    for loop_only in [
        "--ui=stream",
        "--agent-backend",
        "--iterations",
        "--control-port",
    ] {
        assert!(
            !yaml.contains(loop_only),
            "{loop_only} in a playbook: {yaml}"
        );
    }
}

/// The ceilings ride as `plan run` spells them: space-separated, the duration canonicalized to
/// seconds by the CLI's own parse.
#[test]
fn playbook_wrapper_carries_the_ceilings() {
    let yaml = render_playbook(&k8s_profile(""), playbook_launch());
    assert!(yaml.contains("--max-cost 4.5"), "{yaml}");
    assert!(yaml.contains("--max-time 1800s"), "{yaml}");
}

/// Params are operator text landing in a `/bin/sh -c` string: single-quoted, glued before
/// quoting so a `-`-leading value cannot read as a flag, and emitted in map order.
#[test]
fn playbook_params_are_single_quoted_in_deterministic_order() {
    let yaml = render_playbook(&k8s_profile(""), playbook_launch());
    assert!(
        yaml.contains("--param 'depth=--deep' --param 'topic=attention sinks'"),
        "{yaml}"
    );

    let hostile = PlaybookLaunch {
        params: BTreeMap::from([("name".to_string(), "it's".to_string())]),
        ..playbook_launch()
    };
    let yaml = render_playbook(&k8s_profile(""), hostile);
    assert!(yaml.contains(r#"--param 'name=it'\''s'"#), "{yaml}");
}

/// A profile that would make a loop render emit every optional flag must still render a
/// playbook command carrying none of them.
#[test]
fn playbook_render_omits_every_loop_only_flag() {
    let profile = k8s_profile(r#"results_bucket = "s3://crucible-results""#);
    let yaml = render_playbook(&profile, playbook_launch());
    for loop_only in ["--results-bucket", "--pr-repo", "--harness", "--model"] {
        assert!(
            !yaml.contains(loop_only),
            "{loop_only} in a playbook: {yaml}"
        );
    }
}

/// The ingest contract: a playbook pod publishes its session at the same path a loop pod does,
/// under the same two paths (an upload when the profile names a controller, the delimiter
/// otherwise).
#[test]
fn playbook_pod_keeps_the_session_path_and_delimiter() {
    let yaml = render_playbook(&k8s_profile(""), playbook_launch());
    assert!(yaml.contains(r#"cat "$D/state/session.jsonl""#), "{yaml}");
    assert!(
        yaml.contains(crucible_contract::RUN_SESSION_DELIMITER),
        "{yaml}"
    );
    assert!(
            yaml.contains(r#"if [ -z "${CRUCIBLE_CONTROLLER_URL:-}" ] || [ -e "$D/state/session.undelivered" ]; then"#),
            "{yaml}"
        );

    let uploading = k8s_profile(r#"ingest_url = "https://controller.example""#);
    let yaml = render_playbook(&uploading, playbook_launch());
    assert!(
            yaml.contains(r#"if [ -z "${CRUCIBLE_CONTROLLER_URL:-}" ] || [ -e "$D/state/session.undelivered" ]; then"#),
            "the delimiter stays guarded, never unconditional: {yaml}"
        );
    assert!(
        yaml.contains("name: CRUCIBLE_CONTROLLER_URL\n      value: https://controller.example"),
        "{yaml}"
    );
}

fn rerun_launch() -> PlaybookLaunch {
    PlaybookLaunch {
        rerun: Some(RerunLaunch {
            parent: "acme_x_7-1700000000".to_string(),
            from: vec!["triage".to_string(), "it's".to_string()],
        }),
        ..playbook_launch()
    }
}

/// A rerun pod fetches its parent's evidence from the controller it was given, by the parent's
/// run id, and dispatches the named tasks again.
#[test]
fn a_rerun_pod_names_its_parent_on_the_controller() {
    let profile = k8s_profile(r#"ingest_url = "https://controller.example""#);
    let yaml = render_playbook(&profile, rerun_launch());
    assert!(
            yaml.contains(
                r#"--rerun-of "${CRUCIBLE_CONTROLLER_URL}/api/evidence/runs/acme_x_7-1700000000" --from 'triage' --from 'it'\''s'"#
            ),
            "{yaml}"
        );
    assert!(
        !yaml.contains("--resume"),
        "a one-shot pod never resumes: {yaml}"
    );
}

/// A run id is escaped as one URL path segment.
#[test]
fn a_rerun_parent_id_is_one_path_segment() {
    let profile = k8s_profile(r#"ingest_url = "https://controller.example""#);
    let launch = PlaybookLaunch {
        rerun: Some(RerunLaunch {
            parent: "a/b c?d".to_string(),
            from: vec!["t".to_string()],
        }),
        ..playbook_launch()
    };
    let yaml = render_playbook(&profile, launch);
    assert!(
        yaml.contains("/api/evidence/runs/a%2Fb%20c%3Fd\""),
        "{yaml}"
    );
}

/// With persistent state, a restarted rerun pod resumes the rerun its claim holds rather than
/// seeding it from the parent again.
#[test]
fn a_restarted_rerun_pod_resumes() {
    let profile = k8s_profile(
        r#"ingest_url = "https://controller.example"
            state_pvc = "deepgemm-state""#,
    );
    let yaml = render_playbook(&profile, rerun_launch());
    assert!(
            yaml.contains(
                r#"if [ -s "$D/state/session.jsonl" ]; then set -- --resume; else set -- --rerun-of "${CRUCIBLE_CONTROLLER_URL}/api/evidence/runs/acme_x_7-1700000000" --from 'triage' --from 'it'\''s'; fi"#
            ),
            "{yaml}"
        );
    assert!(
        yaml.contains(r#"--param 'topic=attention sinks' "$@""#),
        "{yaml}"
    );
}

/// Without a controller to fetch from, a rerun cannot render.
#[test]
fn a_rerun_needs_a_controller_url() {
    let manifest = playbook_manifest();
    let input = RenderInput::from_playbook_manifest(&manifest, "alpha");
    let err = render(
        input,
        std::path::Path::new("/opt/crucible/domains/alpha"),
        "crucible.toml",
        &k8s_profile(""),
        &RenderOpts {
            playbook: Some(rerun_launch()),
            ..RenderOpts::default()
        },
    )
    .expect_err("a rerun with no controller url");
    assert!(err.to_string().contains("[cluster].ingest_url"), "{err:#}");
}

/// With persistent state a playbook pod survives a crash the way a loop pod does: the kubelet
/// restarts it and the wrapper resumes the run the claim holds. Without it the pod stays
/// one-shot, since a restart would find nothing to resume.
#[test]
fn a_playbook_pod_with_persistent_state_restarts_and_resumes() {
    let profile = k8s_profile(r#"state_pvc = "deepgemm-state""#);
    let yaml = render_playbook(&profile, playbook_launch());
    assert!(yaml.contains("restartPolicy: OnFailure"), "{yaml}");
    assert!(yaml.contains("claimName: deepgemm-state"), "{yaml}");
    assert!(yaml.contains("subPath: state/alpha"), "{yaml}");
    assert!(
        yaml.contains(r#" $([ -s "$D/state/session.jsonl" ] && echo --resume)"#),
        "{yaml}"
    );

    let templated = k8s_profile(
        r#"[cluster.state_pvc]
            storage_class = "shared-vast"
            size = "2Gi"
            "#,
    );
    let yaml = render_playbook(&templated, playbook_launch());
    assert!(yaml.contains("kind: PersistentVolumeClaim"), "{yaml}");
    assert!(yaml.contains("claimName: alpha-state"), "{yaml}");

    let yaml = render_playbook(&k8s_profile(""), playbook_launch());
    assert!(yaml.contains("restartPolicy: Never"), "{yaml}");
    assert!(!yaml.contains("--resume"), "{yaml}");
    assert!(!yaml.contains("run-state"), "{yaml}");
}

/// The two shapes a playbook pack actually takes must render: no `[deploy]` block, and (for a
/// non-sandboxed backend) no `[agent].sandbox_image`. Both are loop-deployment concepts.
#[test]
fn playbook_renders_without_a_deploy_block_or_a_sandbox_image() {
    let profile = k8s_profile("");
    for manifest in [playbook_manifest(), sandboxless_playbook_manifest()] {
        assert!(manifest.deploy.is_none());
        let yaml = render_playbook_manifest(&manifest, &profile, playbook_launch());
        assert!(yaml.contains("crucible plan run --manifest"), "{yaml}");
    }

    let sandboxless = sandboxless_playbook_manifest();
    assert!(
        RenderInput::from_manifest(&sandboxless, "alpha").is_err(),
        "the loop path still needs [deploy]"
    );
}

/// `CRUCIBLE_SANDBOX_DEFAULT_IMAGE` is what the in-pod gateway resolves an openshell task's
/// sandbox from: emitted when the pack declares one, absent (never empty) when it does not.
#[test]
fn playbook_projects_the_sandbox_env_only_when_the_pack_declares_an_image() {
    let profile = k8s_profile("");
    let with = render_playbook_manifest(&playbook_manifest(), &profile, playbook_launch());
    assert!(with.contains("CRUCIBLE_SANDBOX_DEFAULT_IMAGE"), "{with}");
    let without = render_playbook_manifest(
        &sandboxless_playbook_manifest(),
        &profile,
        playbook_launch(),
    );
    assert!(
        !without.contains("CRUCIBLE_SANDBOX_DEFAULT_IMAGE"),
        "{without}"
    );
}

/// Delivery (`--pack`) and command (`--playbook`) are orthogonal, and the controller sends both.
#[test]
fn playbook_composes_with_pack_delivery() {
    let (_, profile) = pack_manifest_and_profile();
    let tmp = Scratch::new("playbook-pack");
    let dir = tmp.path().join("alpha");
    std::fs::create_dir_all(&dir).expect("mkdir pack");
    write_pack_dir(&dir);

    let manifest = playbook_manifest();
    let input = RenderInput::from_playbook_manifest(&manifest, "alpha");
    let yaml = render(
        input,
        &dir,
        "crucible.toml",
        &profile,
        &RenderOpts {
            iterations: 1,
            max_cost: 0.0,
            digests: None,
            pr_repo: None,
            pack: Some(PackDelivery {
                configmap_name: "alpha-pack".to_string(),
                run_name: "alpha".to_string(),
                inputs: Default::default(),
            }),
            clusters_file: None,
            harness: None,
            model: None,
            playbook: Some(playbook_launch()),
            platform: None,
            cluster: None,
        },
    )
    .expect("render");

    assert!(yaml.contains("kind: ConfigMap"), "{yaml}");
    assert!(yaml.contains("pack-stage"), "{yaml}");
    assert!(yaml.contains(PACK_WORKDIR_VOLUME), "{yaml}");
    assert!(yaml.contains("crucible plan run --manifest"), "{yaml}");
}

fn delivered(
    profile: &DeployProfile,
    manifest: &Manifest,
    playbook: Option<PlaybookLaunch>,
) -> String {
    let tmp = Scratch::new("delivered");
    let dir = tmp.path().join("pack");
    std::fs::create_dir_all(&dir).expect("mkdir pack");
    write_pack_dir(&dir);
    let input = match playbook {
        Some(_) => RenderInput::from_playbook_manifest(manifest, "pack"),
        None => RenderInput::from_manifest(manifest, "pack").expect("loop input"),
    };
    render(
        input,
        &dir,
        "crucible.toml",
        profile,
        &RenderOpts {
            pack: Some(PackDelivery {
                configmap_name: "crucible-run-7-pack".to_string(),
                run_name: "crucible-run-7".to_string(),
                inputs: Default::default(),
            }),
            playbook,
            ..RenderOpts::default()
        },
    )
    .expect("render")
}

/// A delivered pack's state lives on the pod's emptyDir, which a container restart keeps, so a
/// delivered playbook resumes with no claim. A loop does not: its exit code reports what the
/// run achieved, and a restart would repeat a finished run.
#[test]
fn a_delivered_playbook_restarts_and_resumes_without_a_claim() {
    let (loop_manifest, profile) = pack_manifest_and_profile();
    let yaml = delivered(&profile, &playbook_manifest(), Some(playbook_launch()));
    assert!(yaml.contains("restartPolicy: OnFailure"), "{yaml}");
    assert!(
        yaml.contains(r#" $([ -s "$D/state/session.jsonl" ] && echo --resume)"#),
        "{yaml}"
    );
    assert!(!yaml.contains("claimName"), "{yaml}");

    let yaml = delivered(&profile, &loop_manifest, None);
    assert!(yaml.contains("restartPolicy: Never"), "{yaml}");
    assert!(!yaml.contains("--resume"), "{yaml}");
}

fn wrapper_of(yaml: &str) -> String {
    use serde::Deserialize;
    serde_norway::Deserializer::from_str(yaml)
        .map(|doc| serde_norway::Value::deserialize(doc).expect("yaml doc"))
        .find(|doc| doc.get("kind").and_then(|k| k.as_str()) == Some("Pod"))
        .and_then(|pod| {
            pod["spec"]["containers"][0]["args"][0]
                .as_str()
                .map(str::to_owned)
        })
        .expect("the pod carries its wrapper")
}

/// Each call is one container start of the same pod: the stand-in `crucible` records its
/// arguments, appends a row to the session log, and exits with `FAKE_RC`.
struct Starts {
    _tmp: Scratch,
    script: String,
    domain: std::path::PathBuf,
    path: std::ffi::OsString,
}

impl Starts {
    fn new(yaml: &str) -> Self {
        Self::with_engine(
            yaml,
            "#!/bin/sh\necho \"$*\" >> \"$FAKE_DIR/calls\"\necho row >> \"$FAKE_DIR/state/session.jsonl\"\nexit \"$FAKE_RC\"\n",
        )
    }

    /// The wrapper with `engine` as its `crucible`.
    fn with_engine(yaml: &str, engine: &str) -> Self {
        let tmp = Scratch::new("wrapper");
        let domain = tmp.path().join("domain");
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&domain).expect("mkdir domain");
        std::fs::create_dir_all(&bin).expect("mkdir bin");
        let fake = bin.join("crucible");
        std::fs::write(&fake, engine).expect("fake crucible");
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).expect("chmod");

        let wrapper = wrapper_of(yaml);
        let (first, rest) = wrapper.split_once('\n').expect("a D= line");
        assert!(first.starts_with("D="), "{wrapper}");
        let mut path = bin.into_os_string();
        path.push(":");
        path.push(std::env::var_os("PATH").unwrap_or_default());
        Starts {
            script: format!("D={}\n{rest}", domain.display()),
            domain,
            path,
            _tmp: tmp,
        }
    }

    fn start(&self, rc: i32) -> Option<i32> {
        self.run(rc).0
    }

    /// One start's exit code and stdout.
    fn run(&self, rc: i32) -> (Option<i32>, String) {
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(&self.script)
            .env("PATH", &self.path)
            .env("FAKE_RC", rc.to_string())
            .env("FAKE_DIR", &self.domain)
            .env("CRUCIBLE_INGEST_URL", "https://ingest.example")
            .output()
            .expect("run the wrapper");
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        )
    }

    fn calls(&self) -> Vec<String> {
        std::fs::read_to_string(self.domain.join("calls"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

#[test]
fn the_playbook_wrapper_resumes_a_crash_and_exits_clean_on_any_verdict() {
    let starts = Starts::new(&render_playbook(
        &k8s_profile(r#"state_pvc = "shared""#),
        playbook_launch(),
    ));
    assert_eq!(starts.start(137), Some(137), "a killed engine restarts");
    assert_eq!(starts.start(101), Some(101), "so does a panic");
    assert_eq!(
        starts.start(i32::from(crate::plan::INVALID_VERDICT_EXIT)),
        Some(0),
        "an invalid verdict is in the log; restarting would repeat it"
    );
    let calls = starts.calls();
    assert!(!calls[0].contains("--resume"), "{calls:?}");
    assert!(calls[1].ends_with("--resume"), "{calls:?}");
    assert!(calls[2].ends_with("--resume"), "{calls:?}");

    let clean = Starts::new(&render_playbook(&k8s_profile(""), playbook_launch()));
    assert_eq!(clean.start(0), Some(0));
    assert_eq!(clean.start(1), Some(1), "an engine error is still an error");
    assert!(
        clean.calls().iter().all(|call| !call.contains("--resume")),
        "a pod that cannot resume never asks to"
    );
}

#[test]
fn the_playbook_wrapper_reports_the_code_of_an_engine_that_settles_at_once() {
    let starts = Starts::with_engine(
        &render_playbook(&k8s_profile(""), playbook_launch()),
        "#!/bin/sh\ntrap 'exit 3' TERM\ntouch \"$FAKE_DIR/started\"\nwhile :; do sleep 0.01; done\n",
    );
    let script = starts.script.replace(
        "kill -TERM \"$engine\" 2>/dev/null'",
        "kill -TERM \"$engine\" 2>/dev/null; sleep 0.5'",
    );
    assert_ne!(script, starts.script);
    let child = std::process::Command::new("sh")
        .arg("-c")
        .arg(&script)
        .env("PATH", &starts.path)
        .env("FAKE_DIR", &starts.domain)
        .env("CRUCIBLE_INGEST_URL", "https://ingest.example")
        .spawn()
        .expect("spawn the wrapper");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !starts.domain.join("started").exists() {
        assert!(std::time::Instant::now() < deadline, "no engine");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let pid = nix::unistd::Pid::from_raw(i32::try_from(child.id()).expect("pid fits"));
    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM).expect("signal the wrapper");
    let out = child.wait_with_output().expect("wait");
    assert_eq!(out.status.code(), Some(0), "a verdict of 3 exits clean");
}

#[test]
fn the_playbook_wrapper_forwards_a_termination_and_waits_for_the_engine() {
    let starts = Starts::with_engine(
        &render_playbook(&k8s_profile(""), playbook_launch()),
        "#!/bin/sh\ntouch \"$FAKE_DIR/started\"\ntrap 'echo stopped > \"$FAKE_DIR/stopped\"; exit 0' TERM\nwhile :; do sleep 0.05; done\n",
    );
    let mut child = std::process::Command::new("sh")
        .arg("-c")
        .arg(&starts.script)
        .env("PATH", &starts.path)
        .env("FAKE_RC", "0")
        .env("FAKE_DIR", &starts.domain)
        .env("CRUCIBLE_INGEST_URL", "https://ingest.example")
        .spawn()
        .expect("spawn the wrapper");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !starts.domain.join("started").exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "the engine never started"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let pid = nix::unistd::Pid::from_raw(i32::try_from(child.id()).expect("pid fits"));
    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM).expect("signal the wrapper");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().expect("wait") {
            break status;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the wrapper did not exit"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    assert!(status.success(), "{status:?}");
    assert!(
        starts.domain.join("stopped").exists(),
        "the engine never saw the termination"
    );
}

#[test]
fn the_loop_wrapper_ends_a_run_its_log_already_closed() {
    let starts = Starts::new(&render_loop_pod(&k8s_profile(r#"state_pvc = "shared""#)));
    assert_eq!(
        starts.start(i32::from(crate::plan::INVALID_VERDICT_EXIT)),
        Some(0),
        "a setup failure is in the log; restarting would repeat it"
    );
    assert_eq!(
        starts.start(1),
        Some(1),
        "an engine error is still an error"
    );
    assert_eq!(starts.start(137), Some(137), "a killed engine restarts");
}

/// The echoed lines of one start's stdout, as `(index, line)`.
fn echoed(stdout: &str) -> Vec<(u64, String)> {
    stdout
        .lines()
        .filter_map(crucible_contract::parse_session_echo)
        .map(|(seq, line)| (seq, line.to_string()))
        .collect()
}

#[test]
fn the_playbook_wrapper_echoes_session_lines_by_their_index_in_the_file() {
    let long = "x".repeat(crucible_contract::RUN_SESSION_ECHO_MAX + 1);
    let starts = Starts::with_engine(
        &render_playbook(&k8s_profile(""), playbook_launch()),
        &format!(
            "#!/bin/sh\ns=\"$FAKE_DIR/state/session.jsonl\"\n\
                 echo '{{\"n\":1}}' >> \"$s\"\nsleep 1\n\
                 printf '{{\"n\":' >> \"$s\"\nsleep 1\necho '2}}' >> \"$s\"\necho '{long}' >> \"$s\"\necho 'a b  c' >> \"$s\"\n\
                 sleep 1\nexit \"$FAKE_RC\"\n"
        ),
    );
    std::fs::create_dir_all(starts.domain.join("state")).expect("state dir");
    std::fs::write(starts.domain.join("state/session.jsonl"), "stale\n").expect("stale log");

    let (rc, stdout) = starts.run(0);
    assert_eq!(rc, Some(0));
    assert_eq!(
        echoed(&stdout),
        vec![
            (1, r#"{"n":1}"#.to_string()),
            (2, r#"{"n":2}"#.to_string()),
            (4, "a b  c".to_string()),
        ],
        "a start that cannot resume drops the old log, a line written in two pieces is echoed \
             whole, and an over-long line keeps its index without being echoed: {stdout}"
    );
}

#[test]
fn a_resumed_playbook_echoes_the_lines_before_it_under_their_own_indices() {
    let starts = Starts::new(&render_playbook(
        &k8s_profile(r#"state_pvc = "shared""#),
        playbook_launch(),
    ));
    let (_, first) = starts.run(137);
    assert_eq!(echoed(&first), vec![(1, "row".to_string())]);
    let (_, second) = starts.run(0);
    assert_eq!(
        echoed(&second),
        vec![(1, "row".to_string()), (2, "row".to_string())]
    );
}

#[test]
fn the_playbook_wrapper_stops_resuming_after_its_bound() {
    let starts = Starts::new(&render_playbook(
        &k8s_profile(r#"state_pvc = "shared""#),
        playbook_launch(),
    ));
    for n in 1..=MAX_PLAYBOOK_STARTS {
        assert_eq!(starts.start(137), Some(137), "start {n}");
    }
    assert_eq!(
        starts.start(137),
        Some(0),
        "the run is left unfinished for the controller to park"
    );
    assert_eq!(starts.calls().len(), MAX_PLAYBOOK_STARTS as usize);
    assert_eq!(
        std::fs::read_to_string(starts.domain.join("state/starts"))
            .expect("starts")
            .trim(),
        (MAX_PLAYBOOK_STARTS + 1).to_string()
    );
}

#[test]
fn every_credential_the_loop_pod_mounts_is_private_to_the_engine() {
    let mut profile = k8s_profile(
        "aws_role_arn = \"arn:aws:iam::1:role/publish\"\n\
         state_pvc = \"shared-state\"\n\
         [kueue]\nclusters = [\"hub\"]\nworkload_namespaces = [\"q\"]\ntls = true\n\
         [buildit]\nnamespace = \"crucible-builds\"\n\
         image = \"registry.example.com/buildit@sha256:1111111111111111111111111111111111111111111111111111111111111111\"\n\
         [buildit.cache]\ntoken_secret = \"buildit-cache-token\"\n",
    );
    profile.cluster.loop_svid = true;
    profile.cluster.sandbox_spiffe_socket = Some("/run/spire/agent.sock".into());
    profile.secrets.push_authfile = Some("quay-push".into());
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("crucible.toml"), "edition = 2\n").unwrap();
    let domain_dir = dir.path().join("alpha");
    std::fs::create_dir_all(&domain_dir).unwrap();
    std::fs::write(domain_dir.join("crucible.toml"), "edition = 2\n").unwrap();
    let manifest = k8s_manifest();
    let input = RenderInput::from_manifest(&manifest, "alpha").expect("render input");
    let yaml = render(
        input,
        &domain_dir,
        "crucible.toml",
        &profile,
        &RenderOpts {
            pack: Some(PackDelivery {
                configmap_name: "alpha-pack".to_string(),
                run_name: "alpha".to_string(),
                inputs: BTreeMap::new(),
            }),
            ..Default::default()
        },
    )
    .expect("render");
    let pod: core::Pod = yaml
        .split("\n---\n")
        .filter_map(|doc| serde_norway::from_str::<core::Pod>(doc).ok())
        .find(|p| p.spec.is_some())
        .expect("loop pod document");
    let container = &pod.spec.unwrap().containers[0];
    let env = |name: &str| {
        container
            .env
            .iter()
            .flatten()
            .find(|e| e.name == name)
            .and_then(|e| e.value.clone())
    };
    let socket = env(crucible_contract::task_servers::ENV_LOOP_SPIFFE_SOCKET).unwrap();
    let domain = Path::new("/opt/crucible/domains/alpha");
    let state = domain.join("state");
    let confinement = crate::plan::confine::Confinement::engine(&state, Some(Path::new(&socket)));
    let exact_public = [domain];
    let public = [
        Path::new(PACK_SRC_DIR),
        Path::new(BUILDIT_BIN_DIR),
        Path::new(crate::deploy::profile::KueueCfg::TLS_CA_MOUNT_DIR),
    ];
    let mounts: Vec<&str> = container
        .volume_mounts
        .iter()
        .flatten()
        .map(|m| m.mount_path.as_str())
        .collect();
    for expected in [
        "/run/spire",
        "/etc/buildit-cache",
        "/var/run/secrets/aws",
        "/etc/quay",
        "/opt/crucible/domains/alpha",
        "/opt/crucible/domains/alpha/state",
        BUILDIT_BIN_DIR,
    ] {
        assert!(
            mounts.contains(&expected),
            "{expected} not mounted: {mounts:?}"
        );
    }
    for private in [
        state.as_path(),
        Path::new(crate::deploy::render::gateway::CLIENT_TLS_DIR),
        Path::new(crucible_contract::git::SHARED_DIR),
    ] {
        assert!(
            confinement.covers(private),
            "{} must be private to the engine",
            private.display()
        );
    }
    for mount in mounts {
        let path = Path::new(mount);
        let is_public = exact_public.contains(&path) || public.iter().any(|p| path.starts_with(p));
        assert!(
            confinement.covers(path) || is_public,
            "{mount} is mounted into the loop pod but neither private to the engine nor listed as \
             public"
        );
    }
}
