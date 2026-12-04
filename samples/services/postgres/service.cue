// A reusable service: a definition that a setup unifies with its own
// values, as in `postgres.#Postgres & {config: password: "devpass"}`.
package postgres

import "github.com/chaoyi/gantry"

#Postgres: gantry.#Service & {
	// The template's parameters. `*` marks a default; a field without one,
	// like password, must be set by the setup.
	config: {
		port:     int | *5432
		password: string
	}

	image: "postgres:16"

	env: {
		POSTGRES_PASSWORD: config.password
		PGPORT:            "\(config.port)"
	}

	ports: ["\(config.port)"]

	// No "ready" here: gantry adds it, passing when both of these pass.
	probes: {
		port: {
			probe: {type: "tcp", port: config.port}
		}
		accepting: {
			probe: {type: "log", success: "ready to accept connections"}
			depends_on: ["port"]
		}
	}
}
