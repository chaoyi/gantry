package redis

import "github.com/chaoyi/gantry"

// A reusable Redis service; see postgres for the pattern.
#Redis: gantry.#Service & {
	config: {
		port: int | *6379
	}

	image: "redis:7-alpine"

	ports: ["\(config.port)"]

	// Defining "ready" replaces the one gantry would add. Here the port
	// opening is not enough: Redis is ready once it says so.
	probes: {
		port: {
			probe: {type: "tcp", port: config.port}
		}
		ready: {
			probe: {type: "log", success: "Ready to accept connections"}
			depends_on: ["port"]
		}
	}
}
