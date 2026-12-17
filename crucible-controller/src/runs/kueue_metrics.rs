//! Leader-only federation of spoke `crucible-kueue` `/metrics` endpoints onto the controller's
//! `/metrics` exposition via each cluster's Kubernetes API Service proxy, tagged with `cluster`.

use crate::config::ControllerCfg;
use crate::metrics::Metrics;
use crate::runs::clusters::ClusterClients;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

const FEDERATE_INTERVAL: Duration = Duration::from_secs(30);
const KUEUE_SERVICE: &str = "crucible-kueue";
const KUEUE_PORT: u16 = 8850;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

pub async fn federate_loop(cfg: ControllerCfg, clusters: Arc<ClusterClients>, metrics: Metrics) {
    let mut tick = tokio::time::interval(FEDERATE_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        federate_once(&cfg, &clusters, &metrics).await;
    }
}

async fn federate_once(cfg: &ControllerCfg, clusters: &ClusterClients, metrics: &Metrics) {
    let profile = match cfg.profile().await {
        Ok(Some(p)) => p,
        Ok(None) => return,
        Err(e) => {
            tracing::debug!(error = %format!("{e:#}"), "kueue metrics federation: reading deploy profile failed");
            return;
        }
    };
    let Some(kueue) = &profile.kueue else {
        return;
    };
    let namespace = kueue.namespace.as_str();
    let schemes: &[&str] = if kueue.tls {
        &["https", "http"]
    } else {
        &["http", "https"]
    };

    let mut scraped = Vec::new();
    for cluster in &kueue.clusters {
        match scrape_cluster(clusters, cluster, namespace, schemes).await {
            Ok(text) => scraped.push((cluster.clone(), text)),
            Err(e) => {
                tracing::debug!(
                    %cluster,
                    namespace,
                    error = %format!("{e:#}"),
                    "kueue metrics federation: scrape failed"
                );
            }
        }
    }
    let merged = merge_prometheus_text(&scraped);
    metrics.set_federated_kueue(merged);
}

#[derive(Debug, thiserror::Error)]
enum ScrapeError {
    #[error("timed out scraping {path}")]
    Timeout { path: String },
    #[error("no proxy scheme configured for {cluster}")]
    NoScheme { cluster: String },
}

async fn scrape_cluster(
    clusters: &ClusterClients,
    cluster: &str,
    namespace: &str,
    schemes: &[&str],
) -> anyhow::Result<String> {
    let client = clusters.client(cluster).await?;
    let mut last_err: Option<anyhow::Error> = None;
    for scheme in schemes {
        let path = format!(
            "/api/v1/namespaces/{namespace}/services/{scheme}:{KUEUE_SERVICE}:{KUEUE_PORT}/proxy/metrics"
        );
        let req = http::Request::get(&path).body(Vec::new())?;
        match tokio::time::timeout(REQUEST_TIMEOUT, client.request_text(req)).await {
            Ok(Ok(text)) => return Ok(text),
            Ok(Err(e)) => last_err = Some(anyhow::Error::new(e)),
            Err(_) => last_err = Some(ScrapeError::Timeout { path }.into()),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        ScrapeError::NoScheme {
            cluster: cluster.to_string(),
        }
        .into()
    }))
}

#[derive(Default)]
struct Family {
    help: Option<String>,
    type_line: Option<String>,
    samples: Vec<String>,
}

fn merge_prometheus_text(sources: &[(String, String)]) -> String {
    let mut families: BTreeMap<String, Family> = BTreeMap::new();

    for (cluster, body) in sources {
        let mut current_family: Option<String> = None;
        for raw in body.lines() {
            let line = raw.trim();
            if line.is_empty() {
                continue;
            }
            if let Some(rest) = line.strip_prefix("# HELP ") {
                if let Some(name) = rest.split_whitespace().next() {
                    if !name.starts_with("crucible_kueue_") {
                        current_family = None;
                        continue;
                    }
                    let fam = families.entry(name.to_string()).or_default();
                    if fam.help.is_none() {
                        fam.help = Some(line.to_string());
                    }
                    current_family = Some(name.to_string());
                }
                continue;
            }
            if let Some(rest) = line.strip_prefix("# TYPE ") {
                if let Some(name) = rest.split_whitespace().next() {
                    if !name.starts_with("crucible_kueue_") {
                        current_family = None;
                        continue;
                    }
                    let fam = families.entry(name.to_string()).or_default();
                    if fam.type_line.is_none() {
                        fam.type_line = Some(line.to_string());
                    }
                    current_family = Some(name.to_string());
                }
                continue;
            }
            if line.starts_with('#') {
                continue;
            }
            let Some(family_name) = current_family.as_ref().cloned().or_else(|| {
                line.split(['{', ' ', '\t'])
                    .next()
                    .filter(|n| n.starts_with("crucible_kueue_"))
                    .map(str::to_string)
            }) else {
                continue;
            };
            if let Some(labeled) = inject_cluster_label(line, cluster) {
                families
                    .entry(family_name)
                    .or_default()
                    .samples
                    .push(labeled);
            }
        }
    }

    let mut out = String::new();
    for fam in families.into_values() {
        if fam.samples.is_empty() {
            continue;
        }
        if let Some(help) = fam.help {
            out.push_str(&help);
            out.push('\n');
        }
        if let Some(type_line) = fam.type_line {
            out.push_str(&type_line);
            out.push('\n');
        }
        for sample in fam.samples {
            out.push_str(&sample);
            out.push('\n');
        }
    }
    out
}

fn escape_label_value(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    for ch in v.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            c => out.push(c),
        }
    }
    out
}

fn inject_cluster_label(line: &str, cluster: &str) -> Option<String> {
    let escaped = escape_label_value(cluster);
    if let Some(brace) = line.find('{') {
        let name = &line[..brace];
        if !name.starts_with("crucible_kueue_") {
            return None;
        }
        let after = &line[brace + 1..];
        if after.starts_with('}') {
            return Some(format!("{name}{{cluster=\"{escaped}\"{after}"));
        }
        return Some(format!("{name}{{cluster=\"{escaped}\",{after}"));
    }
    let sep = line.find([' ', '\t'])?;
    let name = &line[..sep];
    if !name.starts_with("crucible_kueue_") {
        return None;
    }
    Some(format!("{name}{{cluster=\"{escaped}\"}}{}", &line[sep..]))
}

#[cfg(test)]
mod tests {
    use crate::runs::kueue_metrics::merge_prometheus_text;

    #[test]
    fn merge_deduplicates_headers_and_injects_cluster_label_on_every_sample() {
        let waldorf = "\
# HELP crucible_kueue_workloads_pending Pending workloads.
# TYPE crucible_kueue_workloads_pending gauge
crucible_kueue_workloads_pending{queue=\"gpu\",reason=\"Pending\"} 2
# HELP crucible_kueue_results_upload_bytes_total Total bytes.
# TYPE crucible_kueue_results_upload_bytes_total counter
crucible_kueue_results_upload_bytes_total 1024
";
        let pirate = "\
# HELP crucible_kueue_workloads_pending Pending workloads.
# TYPE crucible_kueue_workloads_pending gauge
crucible_kueue_workloads_pending{queue=\"b200\",reason=\"Inadmissible\"} 1
# HELP crucible_kueue_results_upload_bytes_total Total bytes.
# TYPE crucible_kueue_results_upload_bytes_total counter
crucible_kueue_results_upload_bytes_total 2048
";
        let merged = merge_prometheus_text(&[
            ("waldorf".into(), waldorf.into()),
            ("pirate2".into(), pirate.into()),
        ]);

        assert_eq!(
            merged
                .matches("# TYPE crucible_kueue_workloads_pending gauge")
                .count(),
            1,
            "{merged}"
        );
        assert!(
            merged.contains(
                r#"crucible_kueue_workloads_pending{cluster="waldorf",queue="gpu",reason="Pending"} 2"#
            ),
            "{merged}"
        );
        assert!(
            merged.contains(
                r#"crucible_kueue_workloads_pending{cluster="pirate2",queue="b200",reason="Inadmissible"} 1"#
            ),
            "{merged}"
        );
        assert!(
            merged.contains(r#"crucible_kueue_results_upload_bytes_total{cluster="waldorf"} 1024"#),
            "{merged}"
        );
        assert!(
            merged.contains(r#"crucible_kueue_results_upload_bytes_total{cluster="pirate2"} 2048"#),
            "{merged}"
        );
    }
}
