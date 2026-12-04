package webapp

import (
	"list"

	"github.com/chaoyi/gantry"
)

// A service built from this directory, usable more than once in a setup:
// each use renders its own config file and mounts it.
#WebApp: gantry.#Service & {
	config: {
		// The service's key in the setup. Its rendered files land in
		// services/<service>/ next to the generated docker-compose.yml.
		service:      string
		port:         int | *8080
		log_level:    string | *"info"
		env:          string | *"development"
		database_url: string
		redis_url?:   string
		// Bind mounts added after the rendered config.
		mounts: [...string] | *[]
	}

	let configFile = "config-\(config.env).toml"

	// Copied with its Dockerfile to services/<service>/ and built there.
	image: build: {
		context:    "services/webapp"
		dockerfile: "Dockerfile"
	}

	env: {
		PORT:         "\(config.port)"
		DATABASE_URL: config.database_url
		LOG_LEVEL:    config.log_level
		CONFIG_FILE:  "/app/\(configFile)"
		if config.redis_url != _|_ {
			REDIS_URL: config.redis_url
		}
	}

	// The rendered config is mounted from the service's output directory.
	volumes: list.Concat([
		["./services/\(config.service)/\(configFile):/app/\(configFile):ro"],
		config.mounts,
	])

	// Rendered with Tera into services/<service>/; dst is a template too.
	files: [{
		src:      "services/webapp/config.toml.tmpl"
		dst:      "config-{{ env }}.toml"
		template: true
		context: {
			port:      config.port
			log_level: config.log_level
			env:       config.env
			if config.redis_url != _|_ {
				redis_url: config.redis_url
			}
		}
	}]

	probes: http: probe: {type: "tcp", port: config.port}
}
