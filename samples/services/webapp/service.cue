package webapp

import (
	"list"

	"github.com/chaoyi/gantry"
)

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

	volumes: list.Concat([
		["./services/\(config.service)/\(configFile):/app/\(configFile):ro"],
		config.mounts,
	])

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
