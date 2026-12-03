use indexmap::IndexMap;
use serde::Serialize;

use crate::error::Result;

use super::schema::{ImageDef, SetupJson, VolumeConfig};

/// The compose service that runs the gantry supervisor.
pub const SUPERVISOR: &str = "gantry";

#[derive(Serialize)]
struct ComposeFile {
    services: IndexMap<String, ComposeService>,
    #[serde(skip_serializing_if = "IndexMap::is_empty")]
    volumes: IndexMap<String, VolumeConfig>,
}

#[derive(Default, Serialize)]
struct ComposeService {
    #[serde(skip_serializing_if = "Option::is_none")]
    image: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    build: Option<ComposeBuild>,
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    entrypoint: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    container_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    user: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    working_dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hostname: Option<String>,
    #[serde(skip_serializing_if = "IndexMap::is_empty")]
    environment: IndexMap<String, String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    ports: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    volumes: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    cap_add: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    cap_drop: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    privileged: Option<bool>,
    #[serde(skip_serializing_if = "IndexMap::is_empty")]
    labels: IndexMap<String, String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    extra_hosts: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    init: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stop_grace_period: Option<String>,
}

#[derive(Serialize)]
struct ComposeBuild {
    context: String,
    dockerfile: String,
}

/// Generate docker-compose.yml content from a SetupJson.
pub fn generate_compose(setup: &SetupJson) -> Result<String> {
    let mut services = IndexMap::new();

    services.insert(
        SUPERVISOR.to_string(),
        ComposeService {
            image: Some("ghcr.io/chaoyi/gantry:latest".to_string()),
            container_name: Some(format!("{}-{SUPERVISOR}", setup.name)),
            // Gantry has no authentication: publish it to this machine only.
            ports: vec!["127.0.0.1:9090:9090".to_string()],
            volumes: vec![
                "/var/run/docker.sock:/var/run/docker.sock".to_string(),
                "./gantry.yaml:/etc/gantry/config.yaml:ro".to_string(),
            ],
            ..Default::default()
        },
    );

    for (svc_name, svc_def) in &setup.services {
        let (image, build) = match &svc_def.image {
            ImageDef::Prebuilt(img) => (Some(img.clone()), None),
            // The context is copied to services/<name>, Dockerfile included.
            ImageDef::Build { build } => (
                None,
                Some(ComposeBuild {
                    context: format!("./services/{svc_name}"),
                    dockerfile: build.dockerfile.clone(),
                }),
            ),
        };

        services.insert(
            svc_name.clone(),
            ComposeService {
                image,
                build,
                command: svc_def.command.clone(),
                entrypoint: svc_def.entrypoint.clone(),
                container_name: Some(svc_def.container_name.clone()),
                user: svc_def.user.clone(),
                working_dir: svc_def.working_dir.clone(),
                hostname: svc_def.hostname.clone(),
                environment: svc_def.env.clone(),
                ports: svc_def.ports.clone(),
                volumes: svc_def.volumes.clone(),
                cap_add: svc_def.cap_add.clone(),
                cap_drop: svc_def.cap_drop.clone(),
                privileged: svc_def.privileged,
                labels: svc_def.labels.clone(),
                extra_hosts: svc_def.extra_hosts.clone(),
                init: svc_def.init,
                stop_grace_period: svc_def.stop_grace_period.clone(),
            },
        );
    }

    let compose = ComposeFile {
        services,
        volumes: setup.volumes.clone(),
    };
    Ok(serde_yaml::to_string(&compose)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generator::fixture;
    use serde_json::json;

    fn compose(input: serde_json::Value) -> serde_yaml::Value {
        let setup: SetupJson = serde_json::from_value(input).unwrap();
        serde_yaml::from_str(&generate_compose(&setup).unwrap()).unwrap()
    }

    #[test]
    fn adds_the_supervisor_and_every_service() {
        let parsed = compose(fixture::json());
        let services = parsed["services"].as_mapping().unwrap();
        // serde_json sorts the fixture's keys.
        let names: Vec<_> = services.keys().filter_map(|k| k.as_str()).collect();
        assert_eq!(names, ["gantry", "app", "db"]);

        let gantry = &parsed["services"]["gantry"];
        assert_eq!(gantry["image"], "ghcr.io/chaoyi/gantry:latest");
        assert_eq!(gantry["container_name"], "demo-gantry");
        assert_eq!(gantry["ports"][0], "127.0.0.1:9090:9090");
        assert_eq!(
            gantry["volumes"][1],
            "./gantry.yaml:/etc/gantry/config.yaml:ro"
        );
        assert!(gantry.get("command").is_none());
    }

    #[test]
    fn images_are_prebuilt_or_built_from_the_service_directory() {
        let parsed = compose(fixture::json());
        let db = &parsed["services"]["db"];
        assert_eq!(db["image"], "postgres:16");
        assert!(db.get("build").is_none());

        let app = &parsed["services"]["app"];
        assert!(app.get("image").is_none());
        assert_eq!(app["build"]["context"], "./services/app");
        assert_eq!(app["container_name"], "demo-app");
        assert_eq!(app["environment"]["DATABASE_URL"], "postgres://db:5432/app");
    }

    #[test]
    fn startup_order_is_left_to_gantry() {
        let yaml = generate_compose(&fixture::setup()).unwrap();
        assert!(!yaml.contains("depends_on"));
        assert!(!yaml.contains("healthcheck"));
        assert!(!yaml.contains("restart"));
    }

    #[test]
    fn ports_pass_through_unchanged() {
        // gantry probes services over the compose network, so the generator
        // adds no host mapping of its own; ports keep Compose's meaning,
        // where "8080" publishes container port 8080 on an ephemeral host port.
        let parsed = compose(fixture::json());
        let app_ports = parsed["services"]["app"]["ports"].as_sequence().unwrap();
        assert_eq!(app_ports.len(), 1);
        assert_eq!(app_ports[0], "8080");
        assert!(parsed["services"]["db"].get("ports").is_none());
        assert_eq!(
            parsed["services"]["gantry"]["ports"][0],
            "127.0.0.1:9090:9090"
        );
    }

    #[test]
    fn compose_fields_pass_through() {
        let mut input = fixture::json();
        let fields = json!({
            "entrypoint": ["/init.sh", "--start"],
            "user": "1000:1000",
            "working_dir": "/app",
            "hostname": "vpn-node",
            "cap_add": ["NET_ADMIN"],
            "cap_drop": ["ALL"],
            "privileged": true,
            "labels": {"com.example.env": "dev"},
            "extra_hosts": ["host.docker.internal:host-gateway"],
            "init": true,
            "stop_grace_period": "30s",
        });
        for (key, value) in fields.as_object().unwrap() {
            input["services"]["db"][key] = value.clone();
        }
        input["volumes"] = json!({"pgdata": {"driver": "local"}, "cache": {}});
        let parsed = compose(input);

        let db = serde_json::to_value(&parsed["services"]["db"]).unwrap();
        for (key, value) in fields.as_object().unwrap() {
            assert_eq!(&db[key], value, "{key}");
        }
        let volumes = serde_json::to_value(&parsed["volumes"]).unwrap();
        assert_eq!(volumes, json!({"pgdata": {"driver": "local"}, "cache": {}}));
    }

    #[test]
    fn optional_fields_omitted_when_unset() {
        let parsed = compose(fixture::json());
        let db = parsed["services"]["db"].as_mapping().unwrap();
        let keys: Vec<_> = db.keys().filter_map(|k| k.as_str()).collect();
        assert_eq!(keys, ["image", "container_name", "environment"]);
        assert!(parsed.get("volumes").is_none());
    }
}
