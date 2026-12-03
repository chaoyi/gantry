use indexmap::IndexMap;
use serde::Serialize;

use crate::error::Result;

use super::schema::{DefaultsDef, ProbeEntryDef, SetupJson, TargetDef};

/// The gantry.yaml document: the setup's probes, targets and defaults under
/// the supervisor's field names.
#[derive(Serialize)]
struct GantryYaml<'a> {
    services: IndexMap<&'a str, GantryService<'a>>,
    targets: &'a IndexMap<String, TargetDef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    defaults: Option<&'a DefaultsDef>,
}

#[derive(Serialize)]
struct GantryService<'a> {
    container: &'a str,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    start_after: &'a [String],
    probes: &'a IndexMap<String, ProbeEntryDef>,
}

/// Generate gantry.yaml content from a SetupJson.
pub fn generate_gantry_yaml(setup: &SetupJson) -> Result<String> {
    let services = setup
        .services
        .iter()
        .map(|(name, service)| {
            let entry = GantryService {
                container: &service.container_name,
                start_after: &service.start_after,
                probes: &service.probes,
            };
            (name.as_str(), entry)
        })
        .collect();
    let yaml = GantryYaml {
        services,
        targets: &setup.targets,
        defaults: setup.defaults.as_ref(),
    };
    Ok(serde_yaml::to_string(&yaml)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generator::fixture;
    use std::time::Duration;

    #[test]
    fn round_trip_through_gantry_config() {
        let yaml = generate_gantry_yaml(&fixture::setup()).unwrap();
        let config: gantry::config::GantryConfig = serde_yaml::from_str(&yaml).unwrap();

        assert_eq!(config.services["db"].container, "demo-db");
        assert_eq!(config.services["app"].container, "demo-app");
        assert_eq!(config.services["app"].start_after, ["db.ready"]);
        let app = &config.services["app"].probes;
        assert_eq!(app["http"].depends_on, ["db.ready"]);
        assert!(app["http"].readiness);
        assert!(!app["job"].readiness);
        assert_eq!(app["job"].depends_on, ["app.http"]);
        assert_eq!(config.targets["integration"].probes, ["app.ready"]);
        assert_eq!(config.targets["integration"].depends_on, ["infra"]);
        assert_eq!(config.defaults.tcp_probe_timeout, Duration::from_secs(10));
        assert_eq!(config.defaults.log_probe_timeout, Duration::from_secs(30));
        assert_eq!(
            config.defaults.probe_backoff.initial,
            Duration::from_millis(100)
        );
        assert_eq!(config.defaults.probe_backoff.multiplier, 2.0);
    }

    #[test]
    fn omits_defaulted_and_empty_fields() {
        let mut input = fixture::json();
        input.as_object_mut().unwrap().remove("defaults");
        let setup: SetupJson = serde_json::from_value(input).unwrap();
        let yaml = generate_gantry_yaml(&setup).unwrap();

        assert!(!yaml.contains("defaults"));
        // Only the target-only probe states its readiness.
        assert_eq!(yaml.matches("readiness:").count(), 1, "{yaml}");
        let parsed: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
        assert!(parsed["services"]["db"].get("start_after").is_none());
        assert!(parsed["targets"]["infra"].get("depends_on").is_none());
    }
}
