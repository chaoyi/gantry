use indexmap::IndexMap;
use serde::de::IgnoredAny;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

// Every definition denies unknown fields, so a field the CUE schema
// accepts but the generator does not forward fails instead of vanishing.

/// Top-level JSON from `cue export` of a `#Setup`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetupJson {
    pub name: String,
    /// The services as written, before qualification; `services` is used.
    #[serde(default, rename = "input")]
    _input: IgnoredAny,
    pub services: IndexMap<String, ServiceDef>,
    #[serde(default)]
    pub targets: IndexMap<String, TargetDef>,
    #[serde(default)]
    pub defaults: Option<DefaultsDef>,
    #[serde(default)]
    pub files: Vec<FileDef>,
    #[serde(default)]
    pub volumes: IndexMap<String, VolumeConfig>,
}

/// Named volume configuration.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct VolumeConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver: Option<String>,
}

/// A service definition from the CUE export. It serializes as the Compose
/// settings that pass through unchanged, in the order docker-compose.yml
/// lists them; compose.rs adds the image or build.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceDef {
    #[serde(skip_serializing)]
    pub image: ImageDef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entrypoint: Option<Value>,
    pub container_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
    #[serde(default, rename(serialize = "environment"))]
    #[serde(skip_serializing_if = "IndexMap::is_empty")]
    pub env: IndexMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cap_add: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cap_drop: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub privileged: Option<bool>,
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub labels: IndexMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_hosts: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub init: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_grace_period: Option<String>,
    // gantry's own fields, not Compose's.
    #[serde(default, skip_serializing)]
    pub files: Vec<FileDef>,
    #[serde(default, skip_serializing)]
    pub start_after: Vec<String>,
    #[serde(default, skip_serializing)]
    pub probes: IndexMap<String, ProbeEntryDef>,
}

/// Image: pre-built string or build definition.
#[derive(Debug, Clone)]
pub enum ImageDef {
    Prebuilt(String),
    Build { build: BuildDef },
}

impl<'de> Deserialize<'de> for ImageDef {
    // By hand rather than untagged, which would hide the reason a build
    // definition failed to parse.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Build {
            build: BuildDef,
        }
        match Value::deserialize(deserializer)? {
            Value::String(image) => Ok(Self::Prebuilt(image)),
            value => Build::deserialize(value)
                .map(|Build { build }| Self::Build { build })
                .map_err(serde::de::Error::custom),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuildDef {
    pub context: String,
    pub dockerfile: String,
}

/// A file to copy or render as a template.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileDef {
    pub src: String,
    pub dst: String,
    #[serde(default)]
    pub template: bool,
    #[serde(default)]
    pub context: Option<Value>,
}

/// Probe entry, written to gantry.yaml as-is.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeEntryDef {
    /// Passed through; the runtime's parser checks it.
    pub probe: IndexMap<String, Value>,
    #[serde(default = "default_readiness", skip_serializing_if = "is_true")]
    pub readiness: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
}

fn default_readiness() -> bool {
    true
}

fn is_true(value: &bool) -> bool {
    *value
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TargetDef {
    pub probes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DefaultsDef {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tcp_probe_timeout: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_probe_timeout: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe_backoff: Option<BackoffDef>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BackoffDef {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub multiplier: Option<f64>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generator::fixture;
    use serde_json::json;

    #[test]
    fn parses_the_shared_fixture() {
        let setup = fixture::setup();
        assert_eq!(setup.name, "demo");
        assert_eq!(setup.services.len(), 2);
        assert_eq!(setup.targets["integration"].depends_on, ["infra"]);
        assert_eq!(setup.files.len(), 1);

        let app = &setup.services["app"];
        let ImageDef::Build { build } = &app.image else {
            panic!("expected a build image")
        };
        assert_eq!(build.context, "app");
        assert!(app.files[0].template);
        assert_eq!(app.probes["http"].probe["port"], 8080);
        assert!(!app.probes["job"].readiness);
        assert!(app.probes["http"].readiness);

        let ImageDef::Prebuilt(image) = &setup.services["db"].image else {
            panic!("expected a prebuilt image")
        };
        assert_eq!(image, "postgres:16");

        let defaults = setup.defaults.unwrap();
        assert_eq!(defaults.tcp_probe_timeout.as_deref(), Some("10s"));
        assert_eq!(defaults.probe_backoff.unwrap().multiplier, Some(2.0));
    }

    #[test]
    fn parse_minimal() {
        let json = r#"{"name": "test", "services": {}}"#;
        let setup: SetupJson = serde_json::from_str(json).unwrap();
        assert!(setup.services.is_empty());
        assert!(setup.targets.is_empty());
        assert!(setup.defaults.is_none());
        assert!(setup.volumes.is_empty());
    }

    #[test]
    fn unknown_fields_are_rejected_at_every_level() {
        let cases: [(&str, fixture::Mutation); 7] = [
            ("extra", |v| v["extra"] = 1.into()),
            ("restart_on_fail", |v| {
                v["services"]["db"]["restart_on_fail"] = true.into();
            }),
            ("config", |v| v["services"]["db"]["config"] = json!({})),
            ("depend_on", |v| {
                v["services"]["db"]["probes"]["port"]["depend_on"] = json!([]);
            }),
            ("contxt", |v| v["files"][0]["contxt"] = json!({})),
            ("inital", |v| {
                v["defaults"]["probe_backoff"]["inital"] = "1s".into();
            }),
            ("dockerfil", |v| {
                v["services"]["app"]["image"]["build"]["dockerfil"] = "x".into();
            }),
        ];
        for (field, mutate) in cases {
            let mut input = fixture::json();
            mutate(&mut input);
            let error = serde_json::from_value::<SetupJson>(input).unwrap_err();
            assert!(error.to_string().contains(field), "{field}: {error}");
        }
        // cue export also emits the unqualified input.
        let mut input = fixture::json();
        input["input"] = input["services"].clone();
        serde_json::from_value::<SetupJson>(input).unwrap();
    }

    #[test]
    fn entrypoint_accepts_string_or_list() {
        for entrypoint in [
            serde_json::json!("/init.sh"),
            serde_json::json!(["/bin/sh", "-c"]),
        ] {
            let mut input = fixture::json();
            input["services"]["db"]["entrypoint"] = entrypoint.clone();
            let setup: SetupJson = serde_json::from_value(input).unwrap();
            assert_eq!(setup.services["db"].entrypoint, Some(entrypoint));
        }
    }
}
