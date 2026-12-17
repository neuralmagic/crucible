//! OCI registry auth, client configuration, and digest pinning.

use anyhow::{Context, Result};
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use base64::{Engine, alphabet};
use oci_client::client::{ClientConfig, ClientProtocol, linux_amd64_resolver};
use oci_client::secrets::RegistryAuth;
use oci_client::{Client, Reference};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Authfile `auth` tokens are standard base64, but some writers omit padding; decode either.
const AUTHFILE_B64: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

/// Registry ops ride real networks; give each one two extra attempts with a short backoff before
/// failing the whole derivation. Auth errors won't heal, but the retries are cheap next to losing
/// an entire apply to a transient 5xx.
pub(crate) const RETRY_DELAYS: [Duration; 2] = [Duration::from_millis(500), Duration::from_secs(2)];

pub(crate) async fn with_retry<T, Fut>(
    what: &str,
    delays: &[Duration],
    mut op: impl FnMut() -> Fut,
) -> Result<T>
where
    Fut: std::future::Future<Output = Result<T>>,
{
    let mut attempt = 0;
    loop {
        match op().await {
            Ok(v) => return Ok(v),
            Err(e) if attempt < delays.len() => {
                tracing::warn!(
                    attempt = attempt + 1,
                    error = format!("{e:#}"),
                    "{what}: retrying"
                );
                tokio::time::sleep(delays[attempt]).await;
                attempt += 1;
            }
            Err(e) => return Err(e.context(format!("{what} (after {} attempts)", attempt + 1))),
        }
    }
}

/// The authfile keys that may hold creds for `repository` on `registry`, most specific first. An
/// entry may be scoped to a path under the registry (`quay.io/acme`, `quay.io/acme/img`), as
/// containers-auth.json has it, so every `registry/path` prefix of the repository comes before the
/// registry's own keys. Docker Hub is the special case there: `docker login` historically writes
/// the legacy `https://index.docker.io/v1/` key, so a `docker.io` ref must check the whole alias
/// family. Other registries get the plain host plus the `https://`-prefixed spelling some tools
/// write.
fn authfile_keys(registry: &str, repository: &str) -> Vec<String> {
    const DOCKER_ALIASES: [&str; 4] = [
        "docker.io",
        "index.docker.io",
        "registry-1.docker.io",
        "https://index.docker.io/v1/",
    ];
    let mut keys = Vec::new();
    let mut path = repository;
    while !path.is_empty() {
        keys.push(format!("{registry}/{path}"));
        path = path.rsplit_once('/').map_or("", |(parent, _)| parent);
    }
    if DOCKER_ALIASES.contains(&registry) {
        keys.extend(DOCKER_ALIASES.iter().map(|s| s.to_string()));
    } else {
        keys.extend([registry.to_string(), format!("https://{registry}")]);
    }
    keys
}

/// The auth in one `auths.<key>` entry: `auth` (base64 `user:pass`, the common form), else explicit
/// `username`/`password` fields. `None` when the entry carries neither (e.g. an identitytoken-only
/// entry; that needs an OAuth exchange oci-client doesn't do, so we don't pretend).
fn entry_auth(entry: &serde_json::Value) -> Result<Option<RegistryAuth>> {
    if let Some(b64) = entry.get("auth").and_then(|v| v.as_str()) {
        let decoded = AUTHFILE_B64
            .decode(b64.trim())
            .context("decoding the auth token")?;
        let creds = String::from_utf8(decoded).context("auth token is not utf8")?;
        let (user, pass) = creds
            .split_once(':')
            .context("auth token is not user:pass")?;
        return Ok(Some(RegistryAuth::Basic(
            user.to_string(),
            pass.to_string(),
        )));
    }
    let user = entry.get("username").and_then(|v| v.as_str());
    let pass = entry.get("password").and_then(|v| v.as_str());
    if let (Some(user), Some(pass)) = (user, pass) {
        return Ok(Some(RegistryAuth::Basic(
            user.to_string(),
            pass.to_string(),
        )));
    }
    Ok(None)
}

/// Build a [`RegistryAuth`] for `reference` from a docker `config.json`-format authfile (the same file
/// buildah uses), checking every key that can hold its creds, the most specific first (see
/// [`authfile_keys`]). Returns `Anonymous` if the file or the entry is absent, so public bases
/// just work.
fn auth_from_authfile(authfile: &Path, reference: &Reference) -> Result<RegistryAuth> {
    let Ok(text) = std::fs::read_to_string(authfile) else {
        return Ok(RegistryAuth::Anonymous);
    };
    let cfg: serde_json::Value = serde_json::from_str(&text)
        .with_context(|| format!("parsing authfile {}", authfile.display()))?;
    let Some(auths) = cfg.get("auths").and_then(|v| v.as_object()) else {
        return Ok(RegistryAuth::Anonymous);
    };
    for key in authfile_keys(reference.registry(), reference.repository()) {
        if let Some(entry) = auths.get(&key)
            && let Some(auth) = entry_auth(entry)
                .with_context(|| format!("authfile entry `{key}` in {}", authfile.display()))?
        {
            return Ok(auth);
        }
    }
    Ok(RegistryAuth::Anonymous)
}

/// Resolve creds for `reference` the way docker/crane do: the explicit authfile when given, else the
/// operator's default (`$REGISTRY_AUTH_FILE` / `~/.docker/config.json`), else anonymous.
pub fn resolve_auth(authfile: Option<&Path>, reference: &Reference) -> Result<RegistryAuth> {
    match authfile.map(Path::to_path_buf).or_else(default_authfile) {
        Some(f) => auth_from_authfile(&f, reference),
        None => Ok(RegistryAuth::Anonymous),
    }
}

/// Resolve `image_ref` (`registry/repo:tag`) to a digest-pinned ref (`registry/repo@sha256:…`) via the
/// registry's distribution API, with no `crane`/`skopeo` shell-out. `authfile`, when given, supplies creds
/// for a private repo (same docker-config format buildah uses); absent/anonymous otherwise. Blocking
/// wrapper around the async HEAD so it drops into crucible's sync deploy renderer.
pub fn pin_digest(image_ref: &str, authfile: Option<&Path>) -> Result<String> {
    let reference: Reference = image_ref
        .parse()
        .with_context(|| format!("parsing image ref {image_ref}"))?;
    // Already pinned: nothing to resolve, and the registry round-trip would demand creds a
    // render host may not have (a digest ref is immutable by definition).
    if let Some(digest) = reference.digest() {
        let repo = format!("{}/{}", reference.registry(), reference.repository());
        return Ok(format!("{repo}@{digest}"));
    }
    // A private image needs creds; anonymous HEADs 401.
    let auth = resolve_auth(authfile, &reference)?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("building the digest-resolve runtime")?;
    let digest = rt.block_on(async {
        let client = amd64_client();
        with_retry(
            &format!("fetching manifest digest for {image_ref}"),
            &RETRY_DELAYS,
            || async {
                client
                    .fetch_manifest_digest(&reference, &auth)
                    .await
                    .map_err(anyhow::Error::from)
            },
        )
        .await
    })?;
    // Pin against the repo (registry/repo, no tag): `registry/repo:tag` -> `registry/repo@sha256:…`.
    let repo = format!("{}/{}", reference.registry(), reference.repository());
    Ok(format!("{repo}@{digest}"))
}

/// An image ref parsed per the OCI distribution spec (Docker Hub shorthand like `ubuntu` resolves
/// to `docker.io/library/ubuntu`). For keying a credential lookup off an image ref with a proper
/// parse instead of string-splitting.
pub fn reference_of(image_ref: &str) -> Result<Reference> {
    image_ref
        .parse()
        .with_context(|| format!("parsing image ref {image_ref}"))
}

/// The operator's default registry authfile, the way docker/crane find it: `$REGISTRY_AUTH_FILE`, else
/// `$DOCKER_CONFIG/config.json`, else `~/.docker/config.json`. `None` if none exists (anonymous pull).
fn default_authfile() -> Option<PathBuf> {
    if let Ok(f) = std::env::var("REGISTRY_AUTH_FILE") {
        let p = PathBuf::from(f);
        if p.exists() {
            return Some(p);
        }
    }
    let docker_config = std::env::var("DOCKER_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".docker")
        });
    let p = docker_config.join("config.json");
    p.exists().then_some(p)
}

/// The OCI client config every registry call shares. The platform resolver always picks the
/// linux/amd64 entry of a manifest list: the target cluster runs amd64 regardless of where this runs
/// (an arm64 laptop's current-platform resolver would pick the wrong arch or miss). Registries named in
/// `FORGE_INSECURE_REGISTRIES` (comma-separated, e.g. a local `registry:2` in an e2e run) are
/// contacted over plain HTTP; everything else stays HTTPS.
pub fn client_config() -> ClientConfig {
    ClientConfig {
        platform_resolver: Some(Box::new(linux_amd64_resolver)),
        protocol: protocol(std::env::var("FORGE_INSECURE_REGISTRIES").ok().as_deref()),
        ..Default::default()
    }
}

fn protocol(insecure: Option<&str>) -> ClientProtocol {
    let hosts: Vec<String> = insecure
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .map(str::to_string)
        .collect();
    if hosts.is_empty() {
        ClientProtocol::Https
    } else {
        ClientProtocol::HttpsExcept(hosts)
    }
}

fn amd64_client() -> Client {
    Client::new(client_config())
}

// The retry stubs below fail on purpose; a fake failure carries no error contract.
#[cfg(test)]
#[allow(clippy::disallowed_macros)]
mod tests {
    use crate::oci::*;

    #[test]
    fn only_listed_registries_use_plain_http() {
        assert_eq!(protocol(None), ClientProtocol::Https);
        assert_eq!(protocol(Some(" , ")), ClientProtocol::Https);
        assert_eq!(
            protocol(Some("localhost:5001, kind-registry:5000,")),
            ClientProtocol::HttpsExcept(vec![
                "localhost:5001".to_string(),
                "kind-registry:5000".to_string()
            ])
        );
    }

    #[test]
    fn auth_from_missing_authfile_is_anonymous() {
        let a = auth_from_authfile(
            Path::new("/no/such/authfile.json"),
            &image("quay.io/acme/img"),
        )
        .unwrap();
        assert!(matches!(a, RegistryAuth::Anonymous));
    }

    fn image(reference: &str) -> Reference {
        reference_of(reference).unwrap()
    }

    /// Write `contents` to a unique temp authfile; the caller keeps the returned guard alive.
    fn temp_authfile(contents: &str) -> (PathBuf, TempFile) {
        static COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let p = std::env::temp_dir().join(format!(
            "oci-authfile-test-{}-{}.json",
            std::process::id(),
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::write(&p, contents).unwrap();
        (p.clone(), TempFile(p))
    }
    struct TempFile(PathBuf);
    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn auth_from_authfile_reads_the_plain_registry_key() {
        // "user:pass" -> dXNlcjpwYXNz (padded, the docker-written form).
        let (p, _g) = temp_authfile(r#"{"auths":{"quay.io":{"auth":"dXNlcjpwYXNz"}}}"#);
        let a = auth_from_authfile(&p, &image("quay.io/acme/img")).unwrap();
        assert!(matches!(a, RegistryAuth::Basic(u, pw) if u == "user" && pw == "pass"));
        // A registry with no entry stays anonymous.
        let a = auth_from_authfile(&p, &image("ghcr.io/acme/img")).unwrap();
        assert!(matches!(a, RegistryAuth::Anonymous));
    }

    #[test]
    fn auth_from_authfile_prefers_the_most_specific_path_key() {
        // "org:robot", "repo:robot", "host:login".
        let (p, _g) = temp_authfile(
            r#"{"auths":{
                "quay.io":{"auth":"aG9zdDpsb2dpbg=="},
                "quay.io/acme":{"auth":"b3JnOnJvYm90"},
                "quay.io/acme/img":{"auth":"cmVwbzpyb2JvdA=="}
            }}"#,
        );
        let user = |reference: &str| match auth_from_authfile(&p, &image(reference)).unwrap() {
            RegistryAuth::Basic(user, _) => user,
            other => panic!("{reference}: {other:?}"),
        };
        assert_eq!(user("quay.io/acme/img:tag"), "repo");
        assert_eq!(user("quay.io/acme/other"), "org");
        assert_eq!(user("quay.io/acme/nested/img"), "org");
        assert_eq!(user("quay.io/acmecorp/img"), "host");
        assert_eq!(user("quay.io/elsewhere/img"), "host");

        // An entry scoped to one path is not the registry's.
        let (scoped, _g) = temp_authfile(r#"{"auths":{"quay.io/acme":{"auth":"b3JnOnJvYm90"}}}"#);
        let other = auth_from_authfile(&scoped, &image("quay.io/elsewhere/img")).unwrap();
        assert!(matches!(other, RegistryAuth::Anonymous));
    }

    #[test]
    fn auth_from_authfile_finds_docker_io_under_the_legacy_key() {
        // `docker login` writes the legacy v1 URL; a docker.io ref must still find it.
        let (p, _g) =
            temp_authfile(r#"{"auths":{"https://index.docker.io/v1/":{"auth":"dXNlcjpwYXNz"}}}"#);
        let a = auth_from_authfile(&p, &image("ubuntu")).unwrap();
        assert!(matches!(a, RegistryAuth::Basic(u, pw) if u == "user" && pw == "pass"));
    }

    #[test]
    fn auth_from_authfile_takes_explicit_username_password_fields() {
        let (p, _g) =
            temp_authfile(r#"{"auths":{"quay.io":{"username":"bob","password":"s3cret"}}}"#);
        let a = auth_from_authfile(&p, &image("quay.io/acme/img")).unwrap();
        assert!(matches!(a, RegistryAuth::Basic(u, pw) if u == "bob" && pw == "s3cret"));
    }

    #[test]
    fn auth_token_decodes_without_padding() {
        // "user:pass" unpadded would be rejected by a canonical-padding decoder; some writers omit it.
        let (p, _g) = temp_authfile(r#"{"auths":{"quay.io":{"auth":"dXNlcjpwYXNz"}}}"#);
        let padded = auth_from_authfile(&p, &image("quay.io/acme/img")).unwrap();
        // "user:passX" -> dXNlcjpwYXNzWA (unpadded: canonical would be ...WA==).
        let (p2, _g2) = temp_authfile(r#"{"auths":{"quay.io":{"auth":"dXNlcjpwYXNzWA"}}}"#);
        let unpadded = auth_from_authfile(&p2, &image("quay.io/acme/img")).unwrap();
        assert!(matches!(padded, RegistryAuth::Basic(u, pw) if u == "user" && pw == "pass"));
        assert!(matches!(unpadded, RegistryAuth::Basic(u, pw) if u == "user" && pw == "passX"));
    }

    #[tokio::test]
    async fn with_retry_recovers_from_transient_failures_then_gives_up() {
        use std::sync::atomic::{AtomicU32, Ordering};
        // Fails once, then succeeds: the retry absorbs the blip.
        let calls = AtomicU32::new(0);
        let v = with_retry("flaky op", &[Duration::ZERO, Duration::ZERO], || async {
            match calls.fetch_add(1, Ordering::SeqCst) {
                0 => Err(anyhow::anyhow!("transient")),
                n => Ok(n),
            }
        })
        .await
        .unwrap();
        assert_eq!(v, 1, "second attempt's value");
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // Always fails: gives up after 1 + delays.len() attempts with the attempt count in the error.
        let calls = AtomicU32::new(0);
        let err = with_retry("doomed op", &[Duration::ZERO, Duration::ZERO], || async {
            calls.fetch_add(1, Ordering::SeqCst);
            Err::<(), _>(anyhow::anyhow!("permanent"))
        })
        .await
        .unwrap_err();
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert!(err.to_string().contains("after 3 attempts"), "{err:#}");
    }

    #[test]
    fn reference_of_parses_per_spec() {
        let parts = |image_ref: &str| {
            let reference = reference_of(image_ref).unwrap();
            (
                reference.registry().to_string(),
                reference.repository().to_string(),
            )
        };
        let acme = ("quay.io".to_string(), "acme/img".to_string());
        assert_eq!(parts("quay.io/acme/img:m4"), acme);
        let pinned = format!("quay.io/acme/img@sha256:{}", "a".repeat(64));
        assert_eq!(parts(&pinned), acme);
        assert_eq!(parts("registry:5000/ns/img:tag").0, "registry:5000");
        // Docker Hub shorthand resolves to docker.io.
        let ubuntu = ("docker.io".to_string(), "library/ubuntu".to_string());
        assert_eq!(parts("library/ubuntu:24.04"), ubuntu);
        assert_eq!(parts("ubuntu"), ubuntu);
        assert!(reference_of("not a ref").is_err());
    }

    #[test]
    fn pin_digest_short_circuits_an_already_pinned_ref() {
        // No registry, no creds: a digest ref must round-trip without any network I/O
        // (the host resolves only if contacted, and nothing serves on this name).
        let pinned = "registry.invalid/team/app@sha256:9ff216e487ce3574b35003fc4cb98ba307d22cf5ae3c9066d36ebcb6f153bd5b";
        assert_eq!(pin_digest(pinned, None).unwrap(), pinned);
    }
}
