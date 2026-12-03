// Sets every field the schema accepts at least once. `cue vet ./...` checks
// it against the schema; gantry-cue's every_schema_field_reaches_output test
// exports it and checks that each field reaches the generated files.
package allfields

import "github.com/chaoyi/gantry"

gantry.#Setup & {
	name: "allfields"
	input: {
		db: {
			config: password: "pw"
			container_name: "custom-db"
			image:          "postgres:16"
			command: ["postgres", "-c", "fsync=off"]
			entrypoint:  "docker-entrypoint.sh"
			user:        "postgres"
			working_dir: "/var/lib/postgresql"
			hostname:    "database"
			env: POSTGRES_PASSWORD: config.password
			ports: ["5432"]
			volumes: ["pgdata:/var/lib/postgresql/data"]
			cap_add: ["SYS_NICE"]
			cap_drop: ["NET_RAW"]
			privileged: false
			labels: "com.example.role": "db"
			extra_hosts: ["host.docker.internal:host-gateway"]
			init:              true
			stop_grace_period: "1m30s"
			probes: {
				port: probe: {type: "tcp", host: "database", port: 5432, timeout: "5s"}
				accepting: {
					probe: {type: "log", success: "ready to accept", failure: "FATAL", timeout: "30s"}
					depends_on: ["port"]
				}
			}
		}
		app: {
			image: build: {context: "app", dockerfile: "docker/Dockerfile"}
			command: "serve"
			entrypoint: ["/bin/sh", "-c"]
			files: [
				{src: "app/config.tmpl", dst: "conf/config-{{ env }}.toml", template: true, context: env: "dev"},
				{src: "app/static/", dst: "static/"},
				{src: "app/motd.txt", dst: "motd.txt", template: false},
			]
			start_after: ["db.ready"]
			probes: {
				http: {probe: {type: "tcp", port: 8080}, depends_on: ["db.accepting"]}
				job: {probe: {type: "log", success: "job done"}, readiness: false, depends_on: ["http"]}
				ready: {probe: type: "meta", depends_on: ["http"]}
			}
		}
	}
	targets: {
		infra: probes: ["db.ready"]
		jobs: {probes: ["app.job"], depends_on: ["infra"]}
	}
	defaults: {
		tcp_probe_timeout: "2s"
		log_probe_timeout: "20s"
		probe_backoff: {initial: "50ms", max: "2s", multiplier: 1.5}
	}
	files: [{src: "shared/hosts.tmpl", dst: "hosts-{{ env }}", template: true, context: env: "dev"}]
	volumes: {
		pgdata: driver: "local"
		scratch: {}
	}
}
