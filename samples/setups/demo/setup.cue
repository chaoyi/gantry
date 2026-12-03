package demo

import (
	"github.com/chaoyi/gantry"
	"github.com/chaoyi/gantry/samples/services/postgres"
	"github.com/chaoyi/gantry/samples/services/redis"
	"github.com/chaoyi/gantry/samples/services/webapp"
)

// Shared infrastructure
let _db = postgres.#Postgres & {config: password: "devpass"}
let _cache = redis.#Redis
let _dbUrl = "postgres://db:\(_db.config.port)/app"
let _redisUrl = "redis://cache:\(_cache.config.port)"
let _env = "development"
let _appPort = 8080
let _workerPort = 8080
let _routes = "./shared/routes-\(_env).conf:/app/routes.conf:ro"

gantry.#Setup & {
	name: "demo"
	input: {
		// Database files persist in a named volume across down and up.
		db: _db & {volumes: ["pgdata:/var/lib/postgresql/data"]}
		cache: _cache

		// Web app — its rendered config and the shared routes mounted
		app: webapp.#WebApp & {
			config: {
				service:      "app"
				env:          _env
				database_url: _dbUrl
				redis_url:    _redisUrl
				mounts: [_routes]
			}
			start_after: ["db.ready", "cache.ready"]
			probes: http: depends_on: ["db.ready", "cache.ready"]
		}

		// Worker — same template with its own rendered config
		worker: webapp.#WebApp & {
			config: {
				service:      "worker"
				database_url: _dbUrl
				redis_url:    _redisUrl
				mounts: [_routes]
			}
			command: ["/entrypoint.sh"]
			env: MODE: "worker"
			start_after: ["db.ready", "cache.ready"]
			// An event, not readiness: worker.ready leaves it out and only
			// the queue target checks it.
			probes: queue: {
				probe: {type: "log", success: "consuming from queue"}
				readiness: false
				depends_on: ["cache.ready"]
			}
		}
	}

	targets: {
		infra: probes: ["db.ready", "cache.ready"]
		integration: {
			probes:     ["app.ready", "worker.ready"]
			depends_on: ["infra"]
		}
		queue: {
			probes:     ["worker.queue"]
			depends_on: ["integration"]
		}
	}

	volumes: pgdata: {}

	// Shared file — references values from multiple services
	files: [{
		src:      "shared/routes.conf.tmpl"
		dst:      "routes-{{ env }}.conf"
		template: true
		context: {
			env:         _env
			app_port:    _appPort
			worker_port: _workerPort
		}
	}]

	defaults: {
		tcp_probe_timeout:  "10s"
		log_probe_timeout:  "15s"
		probe_backoff: {
			initial:    "100ms"
			max:        "3s"
			multiplier: 2
		}
	}
}
