use indexmap::IndexMap;
use serde::Serialize;

use crate::error::Result;

use super::schema::{ImageDef, ServiceDef, SetupJson, VolumeConfig};

/// The compose service that runs the gantry supervisor.
pub const SUPERVISOR: &str = "gantry";

#[derive(Serialize)]
struct ComposeFile<'a> {
    services: IndexMap<&'a str, ComposeService<'a>>,
    #[serde(skip_serializing_if = "IndexMap::is_empty")]
    volumes: &'a IndexMap<String, VolumeConfig>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum ComposeService<'a> {
    Supervisor(Supervisor),
    Service(Service<'a>),
}

#[derive(Serialize)]
struct Supervisor {
    image: &'static str,
    container_name: String,
    ports: [&'static str; 1],
    volumes: [&'static str; 2],
}

#[derive(Serialize)]
struct Service<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    image: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    build: Option<Build<'a>>,
    /// Every other Compose setting passes through.
    #[serde(flatten)]
    settings: &'a ServiceDef,
}

#[derive(Serialize)]
struct Build<'a> {
    context: String,
    dockerfile: &'a str,
}

/// Generate docker-compose.yml content from a SetupJson.
pub fn generate_compose(setup: &SetupJson) -> Result<String> {
    let mut services = IndexMap::new();

    let supervisor = Supervisor {
        image: "ghcr.io/chaoyi/gantry:latest",
        container_name: format!("{}-{SUPERVISOR}", setup.name),
        // Gantry has no authentication: publish it to this machine only.
        ports: ["127.0.0.1:9090:9090"],
        volumes: [
            "/var/run/docker.sock:/var/run/docker.sock",
            "./gantry.yaml:/etc/gantry/config.yaml:ro",
        ],
    };
    services.insert(SUPERVISOR, ComposeService::Supervisor(supervisor));

    for (svc_name, svc_def) in &setup.services {
        let (image, build) = match &svc_def.image {
            ImageDef::Prebuilt(image) => (Some(image.as_str()), None),
            // The context is copied to services/<name>, Dockerfile included.
            ImageDef::Build { build } => {
                let build = Build {
                    context: format!("./services/{svc_name}"),
                    dockerfile: &build.dockerfile,
                };
                (None, Some(build))
            }
        };
        let service = Service {
            image,
            build,
            settings: svc_def,
        };
        services.insert(svc_name, ComposeService::Service(service));
    }

    let compose = ComposeFile {
        services,
        volumes: &setup.volumes,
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

    fn keys(service: &serde_yaml::Value) -> Vec<&str> {
        let mapping = service.as_mapping().unwrap();
        mapping.keys().filter_map(|k| k.as_str()).collect()
    }

    #[test]
    fn optional_fields_omitted_when_unset() {
        let parsed = compose(fixture::json());
        let db = keys(&parsed["services"]["db"]);
        assert_eq!(db, ["image", "container_name", "environment"]);
        assert!(parsed.get("volumes").is_none());
    }

    #[test]
    fn gantry_fields_stay_out_of_compose() {
        // The fixture's app sets files, start_after and probes.
        let parsed = compose(fixture::json());
        let app = keys(&parsed["services"]["app"]);
        assert_eq!(app, ["build", "container_name", "environment", "ports"]);
    }
}
