use indexmap::IndexMap;
use serde::Deserialize;
use std::path::Path;
use std::time::Duration;

use crate::error::{GantryError, Result};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GantryConfig {
    #[serde(deserialize_with = "deserialize_services")]
    pub services: IndexMap<String, ServiceConfig>,
    pub targets: IndexMap<String, TargetConfig>,
    #[serde(default)]
    pub defaults: DefaultsConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceConfig {
    pub container: String,
    #[serde(default)]
    pub start_after: Vec<String>,
    #[serde(default)]
    pub probes: IndexMap<String, ProbeEntry>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeEntry {
    pub probe: ProbeConfig,
    /// Include this probe in service readiness and service-wide checks.
    #[serde(default = "default_readiness")]
    pub readiness: bool,
    #[serde(default)]
    pub depends_on: Vec<String>,
}

fn default_readiness() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", deny_unknown_fields)]
pub enum ProbeConfig {
    #[serde(rename = "tcp")]
    Tcp {
        /// Host to probe. Defaults to the service name (docker-compose DNS).
        #[serde(default)]
        host: Option<String>,
        port: u16,
        #[serde(default, deserialize_with = "deserialize_optional_duration")]
        timeout: Option<Duration>,
    },
    #[serde(rename = "log")]
    Log {
        success: String,
        #[serde(default)]
        failure: Option<String>,
        #[serde(default, deserialize_with = "deserialize_optional_duration")]
        timeout: Option<Duration>,
    },
    #[serde(rename = "meta")]
    Meta,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TargetConfig {
    pub probes: Vec<String>,
    #[serde(default)]
    pub depends_on: Vec<String>,
}

fn deserialize_services<'de, D>(
    deserializer: D,
) -> std::result::Result<IndexMap<String, ServiceConfig>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let services = IndexMap::<String, ServiceConfig>::deserialize(deserializer)?;
    for (service, config) in &services {
        // A probe reference `service.probe` splits at the first period.
        if service.contains('.') {
            return Err(serde::de::Error::custom(format!(
                "service '{service}': a service name cannot contain '.'"
            )));
        }
        for (probe, entry) in &config.probes {
            if probe == "ready" && !entry.readiness {
                return Err(serde::de::Error::custom(format!(
                    "probe {service}.ready: readiness must be true"
                )));
            }
            if let ProbeConfig::Log {
                success, failure, ..
            } = &entry.probe
            {
                crate::probe::log::validate_patterns(success, failure.as_deref()).map_err(|e| {
                    serde::de::Error::custom(format!("probe {service}.{probe}: {e}"))
                })?;
            }
        }
    }
    Ok(services)
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DefaultsConfig {
    #[serde(
        default = "default_tcp_timeout",
        deserialize_with = "deserialize_duration"
    )]
    pub tcp_probe_timeout: Duration,
    #[serde(
        default = "default_log_timeout",
        deserialize_with = "deserialize_duration"
    )]
    pub log_probe_timeout: Duration,
    #[serde(default)]
    pub probe_backoff: BackoffConfig,
}

impl Default for DefaultsConfig {
    fn default() -> Self {
        Self {
            tcp_probe_timeout: default_tcp_timeout(),
            log_probe_timeout: default_log_timeout(),
            probe_backoff: BackoffConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackoffConfig {
    #[serde(
        default = "default_backoff_initial",
        deserialize_with = "deserialize_duration"
    )]
    pub initial: Duration,
    #[serde(
        default = "default_backoff_max",
        deserialize_with = "deserialize_duration"
    )]
    pub max: Duration,
    #[serde(default = "default_backoff_multiplier")]
    pub multiplier: f64,
}

impl Default for BackoffConfig {
    fn default() -> Self {
        Self {
            initial: default_backoff_initial(),
            max: default_backoff_max(),
            multiplier: default_backoff_multiplier(),
        }
    }
}

fn default_tcp_timeout() -> Duration {
    Duration::from_secs(10)
}
fn default_log_timeout() -> Duration {
    Duration::from_secs(30)
}
fn default_backoff_initial() -> Duration {
    Duration::from_millis(100)
}
fn default_backoff_max() -> Duration {
    Duration::from_secs(5)
}
fn default_backoff_multiplier() -> f64 {
    2.0
}

fn deserialize_duration<'de, D>(deserializer: D) -> std::result::Result<Duration, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let s = String::deserialize(deserializer)?;
    parse_duration(&s).map_err(serde::de::Error::custom)
}

fn deserialize_optional_duration<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<Duration>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer)?
        .map(|s| parse_duration(&s))
        .transpose()
        .map_err(serde::de::Error::custom)
}

pub fn parse_duration(s: &str) -> std::result::Result<Duration, String> {
    let s = s.trim();
    let (number, scale): (_, fn(u64) -> Option<Duration>) = if let Some(ms) = s.strip_suffix("ms") {
        (ms, |n| Some(Duration::from_millis(n)))
    } else if let Some(secs) = s.strip_suffix('s') {
        (secs, |n| Some(Duration::from_secs(n)))
    } else if let Some(mins) = s.strip_suffix('m') {
        (mins, |n| n.checked_mul(60).map(Duration::from_secs))
    } else {
        return Err(format!(
            "invalid duration format: {s} (expected e.g. 100ms, 10s, 2m)"
        ));
    };
    let n: u64 = number
        .trim()
        .parse()
        .map_err(|e| format!("invalid duration: {e}"))?;
    scale(n).ok_or_else(|| format!("duration is too large: {s}"))
}

impl ProbeConfig {
    pub fn timeout(&self, defaults: &DefaultsConfig) -> Option<Duration> {
        match self {
            Self::Tcp { timeout, .. } => Some(timeout.unwrap_or(defaults.tcp_probe_timeout)),
            Self::Log { timeout, .. } => Some(timeout.unwrap_or(defaults.log_probe_timeout)),
            Self::Meta => None,
        }
    }

    /// Human-readable probe type string for display (e.g. "tcp:5432", "log", "meta").
    pub fn display_type(&self) -> String {
        match self {
            Self::Tcp { port, .. } => format!("tcp:{port}"),
            Self::Log { .. } => "log".into(),
            Self::Meta => "meta".into(),
        }
    }

    pub fn is_meta(&self) -> bool {
        matches!(self, Self::Meta)
    }
}

impl GantryConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let content = std::fs::read_to_string(path)
            .map_err(|e| GantryError::Config(format!("failed to read {}: {e}", path.display())))?;
        Self::parse(&content)
    }

    /// Parse and normalize a gantry.yaml document. Reference and cycle checks
    /// belong to `DependencyGraph::build`.
    pub fn parse(content: &str) -> Result<Self> {
        let mut config: GantryConfig = serde_yaml::from_str(content)?;
        let backoff = &config.defaults.probe_backoff;
        if backoff.initial.is_zero()
            || backoff.max < backoff.initial
            || !backoff.multiplier.is_finite()
            || backoff.multiplier <= 0.0
        {
            return Err(GantryError::Config(
                "probe_backoff requires 0 < initial <= max and a finite positive multiplier".into(),
            ));
        }
        config.auto_generate_ready_probes();
        config.topo_sort_probes();
        Ok(config)
    }

    /// Topologically sort probes within each service so sources come before dependents.
    /// Falls back to original order for probes in cycles.
    pub(crate) fn topo_sort_probes(&mut self) {
        use petgraph::algo::toposort;
        use petgraph::graph::DiGraph;
        use std::collections::HashMap;

        for (svc_name, svc) in &mut self.services {
            let probe_names: Vec<String> = svc.probes.keys().cloned().collect();
            if probe_names.len() <= 1 {
                continue;
            }

            let mut graph = DiGraph::<String, ()>::new();
            let mut node_map: HashMap<String, petgraph::graph::NodeIndex> = HashMap::new();

            for pn in &probe_names {
                let idx = graph.add_node(pn.clone());
                node_map.insert(pn.clone(), idx);
            }

            for (pn, probe) in svc.probes.iter() {
                let to = node_map[pn];
                for dep in &probe.depends_on {
                    // Only intra-service deps affect ordering
                    if let Some((dep_svc, dep_probe)) = dep.split_once('.')
                        && dep_svc == svc_name
                        && let Some(&from) = node_map.get(dep_probe)
                    {
                        graph.add_edge(from, to, ());
                    }
                }
            }

            let sorted = match toposort(&graph, None) {
                Ok(order) => order
                    .into_iter()
                    .map(|idx| graph[idx].clone())
                    .collect::<Vec<_>>(),
                Err(_) => continue, // Cycle — keep original order
            };

            let mut new_probes = IndexMap::new();
            for pn in &sorted {
                if let Some(probe) = svc.probes.swap_remove(pn) {
                    new_probes.insert(pn.clone(), probe);
                }
            }
            svc.probes = new_probes;
        }
    }

    pub(crate) fn auto_generate_ready_probes(&mut self) {
        for (svc_name, svc) in &mut self.services {
            if svc.probes.is_empty() || svc.probes.contains_key("ready") {
                continue;
            }
            let dep_probes: Vec<String> = svc
                .probes
                .iter()
                .filter(|(_, entry)| entry.readiness)
                .map(|(probe_name, _)| format!("{svc_name}.{probe_name}"))
                .collect();
            svc.probes.insert(
                "ready".to_string(),
                ProbeEntry {
                    probe: ProbeConfig::Meta,
                    readiness: true,
                    depends_on: dep_probes,
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_duration_variants() {
        assert_eq!(parse_duration("100ms").unwrap(), Duration::from_millis(100));
        assert_eq!(parse_duration("10s").unwrap(), Duration::from_secs(10));
        assert_eq!(parse_duration("2m").unwrap(), Duration::from_secs(120));
        assert!(parse_duration("18446744073709551615m").is_err());
    }

    #[test]
    fn invalid_log_patterns_name_the_probe_and_field() {
        for (success, failure, field) in [("[", "^failed$", "success"), ("^ready$", "[", "failure")]
        {
            let yaml = format!(
                "services:\n  db:\n    container: db\n    probes:\n      accepting:\n        probe: {{type: log, success: '{success}', failure: '{failure}'}}\ntargets: {{}}"
            );
            let error = serde_yaml::from_str::<GantryConfig>(&yaml)
                .unwrap_err()
                .to_string();
            assert!(
                error.contains(&format!("probe db.accepting: invalid {field} pattern")),
                "{error}"
            );
        }
    }

    #[test]
    fn probe_deadline_uses_defaults_unless_overridden() {
        let config: GantryConfig = serde_yaml::from_str(
            r#"
services:
  db:
    container: db
    probes:
      tcp: {probe: {type: tcp, port: 80}}
      log: {probe: {type: log, success: online}}
      short: {probe: {type: log, success: online, timeout: 80ms}}
targets: {}
defaults: {tcp_probe_timeout: 2s, log_probe_timeout: 3s}
"#,
        )
        .unwrap();
        let probes = &config.services["db"].probes;
        assert_eq!(
            probes["tcp"].probe.timeout(&config.defaults),
            Some(Duration::from_secs(2))
        );
        assert_eq!(
            probes["log"].probe.timeout(&config.defaults),
            Some(Duration::from_secs(3))
        );
        assert_eq!(
            probes["short"].probe.timeout(&config.defaults),
            Some(Duration::from_millis(80))
        );
    }

    #[test]
    fn unknown_keys_are_rejected_at_every_level() {
        for (yaml, key) in [
            ("services: {}\ntargets: {}\nextra: 1", "extra"),
            (
                "services: {db: {container: db, restart_on_fail: true}}\ntargets: {}",
                "restart_on_fail",
            ),
            (
                "services: {db: {container: db, probes: {p: {probe: {type: tcp, port: 1}, depend_on: [db.q]}}}}\ntargets: {}",
                "depend_on",
            ),
            (
                "services: {db: {container: db, probes: {p: {probe: {type: tcp, port: 1, sucess: x}}}}}\ntargets: {}",
                "sucess",
            ),
            (
                "services: {}\ntargets: {t: {probes: [], depend_on: []}}",
                "depend_on",
            ),
            (
                "services: {}\ntargets: {}\ndefaults: {restart_on_fail: false}",
                "restart_on_fail",
            ),
            (
                "services: {}\ntargets: {}\ndefaults: {probe_backoff: {inital: 1s}}",
                "inital",
            ),
        ] {
            let error = GantryConfig::parse(yaml).unwrap_err().to_string();
            assert!(
                error.contains(&format!("unknown field `{key}`")),
                "{yaml}: {error}"
            );
        }
    }

    #[test]
    fn parse_minimal_config() {
        let yaml = r#"
services:
  db:
    container: demo-db-1
    probes:
      port:
        probe:
          type: tcp
          port: 5432
          timeout: 10s
targets:
  db-ready:
    probes: [db.ready]
"#;
        let config: GantryConfig = serde_yaml::from_str(yaml).unwrap();
        assert!(config.services.contains_key("db"));
        assert!(config.targets.contains_key("db-ready"));
    }

    #[test]
    fn auto_generate_ready() {
        let yaml = r#"
services:
  db:
    container: demo-db-1
    probes:
      port:
        probe:
          type: tcp
          port: 5432
          timeout: 10s
      accepting:
        probe:
          type: log
          success: "ready to accept connections"
          timeout: 30s
        depends_on: [db.port]
targets:
  db-ready:
    probes: [db.ready]
"#;
        let mut config: GantryConfig = serde_yaml::from_str(yaml).unwrap();
        config.auto_generate_ready_probes();
        let db = &config.services["db"];
        assert!(db.probes.contains_key("ready"));
        let ready = &db.probes["ready"];
        assert!(matches!(ready.probe, ProbeConfig::Meta));
        assert!(ready.depends_on.contains(&"db.port".to_string()));
        assert!(ready.depends_on.contains(&"db.accepting".to_string()));
    }

    #[test]
    fn target_only_probes_stay_selectable_outside_generated_readiness() {
        let mut config: GantryConfig = serde_yaml::from_str(
            r#"
services:
  worker:
    container: worker
    probes:
      port: {probe: {type: tcp, port: 80}}
      job: {probe: {type: log, success: done}, readiness: false, depends_on: [worker.port]}
  observer:
    container: observer
    probes:
      message: {probe: {type: log, success: delivered}, readiness: false}
  empty: {container: empty}
targets: {scenario: {probes: [worker.job, observer.message]}}
"#,
        )
        .unwrap();
        config.auto_generate_ready_probes();
        let worker = &config.services["worker"].probes;
        assert!(worker["port"].readiness);
        assert!(!worker["job"].readiness);
        assert_eq!(worker["job"].depends_on, ["worker.port"]);
        assert_eq!(worker["ready"].depends_on, ["worker.port"]);
        let observer = &config.services["observer"].probes;
        assert!(observer["ready"].readiness);
        assert!(observer["ready"].depends_on.is_empty());
        assert!(config.services["empty"].probes.is_empty());
        assert_eq!(
            config.targets["scenario"].probes,
            ["worker.job", "observer.message"]
        );
    }

    #[test]
    fn a_service_name_cannot_contain_the_reference_separator() {
        // Accepted, `web.v2.port` would name probe `v2.port` of service `web`.
        let yaml = "services: {web.v2: {container: web, probes: {port: {probe: {type: tcp, port: 80}}}}}\ntargets: {}";
        let error = GantryConfig::parse(yaml).unwrap_err().to_string();
        assert!(
            error.contains("service 'web.v2': a service name cannot contain '.'"),
            "{error}"
        );
    }

    #[test]
    fn reserved_ready_cannot_opt_out_of_service_readiness() {
        let yaml = "services: {db: {container: db, probes: {ready: {probe: {type: meta}, readiness: false}}}}\ntargets: {}";
        let error = serde_yaml::from_str::<GantryConfig>(yaml).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("probe db.ready: readiness must be true")
        );
    }

    #[test]
    fn topo_sort_probes_order() {
        let yaml = r#"
services:
  app:
    container: app-1
    probes:
      ready:
        probe: { type: meta }
        depends_on: [app.http]
      http:
        probe: { type: tcp, port: 8080, timeout: 10s }
        depends_on: [app.init]
      init:
        probe: { type: log, success: "ready", timeout: 10s }
targets: {}
"#;
        let mut config: GantryConfig = serde_yaml::from_str(yaml).unwrap();
        config.topo_sort_probes();
        let probe_names: Vec<&str> = config.services["app"]
            .probes
            .keys()
            .map(|s| s.as_str())
            .collect();
        // init before http before ready
        assert_eq!(probe_names, vec!["init", "http", "ready"]);
    }

    #[test]
    fn topo_sort_probes_cycle_keeps_original() {
        let yaml = r#"
services:
  svc:
    container: svc-1
    probes:
      a:
        probe: { type: tcp, port: 1, timeout: 1s }
        depends_on: [svc.b]
      b:
        probe: { type: tcp, port: 2, timeout: 1s }
        depends_on: [svc.a]
targets: {}
"#;
        let mut config: GantryConfig = serde_yaml::from_str(yaml).unwrap();
        config.topo_sort_probes();
        // Cycle → original order preserved
        let probe_names: Vec<&str> = config.services["svc"]
            .probes
            .keys()
            .map(|s| s.as_str())
            .collect();
        assert_eq!(probe_names, vec!["a", "b"]);
    }

    #[test]
    fn topo_sort_ignores_cross_service_deps() {
        let yaml = r#"
services:
  db:
    container: db-1
    probes:
      port:
        probe: { type: tcp, port: 5432, timeout: 10s }
  app:
    container: app-1
    probes:
      http:
        probe: { type: tcp, port: 8080, timeout: 10s }
        depends_on: [db.port]
      init:
        probe: { type: log, success: "ok", timeout: 10s }
targets: {}
"#;
        let mut config: GantryConfig = serde_yaml::from_str(yaml).unwrap();
        config.topo_sort_probes();
        // http depends on db.port (cross-service) — doesn't affect intra-service ordering
        // init and http have no intra-service dep, so order is preserved
        let probe_names: Vec<&str> = config.services["app"]
            .probes
            .keys()
            .map(|s| s.as_str())
            .collect();
        assert!(probe_names.contains(&"http"));
        assert!(probe_names.contains(&"init"));
    }
}
