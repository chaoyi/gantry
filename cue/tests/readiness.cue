package tests

import "github.com/chaoyi/gantry"

let eventProbe = {probe: {type: "log", success: "done"}, readiness: false}
let setup = gantry.#Setup & {
	name: "test"
	input: {
		worker: {
			image: "worker"
			probes: {
				port: probe: {type: "tcp", port: 80}
				job: eventProbe & {depends_on: ["port"]}
			}
		}
		explicit: {
			image: "worker"
			probes: {
				event: eventProbe
				ready: {probe: type: "meta", depends_on: ["event"]}
			}
		}
		empty: {image: "empty", probes: {}}
	}
}

// Qualification prefixes local refs and keeps readiness: false. gantry itself
// adds "ready" to services that do not define it.
jobDependency: setup.services.worker.probes.job.depends_on & ["worker.port"]
jobReadiness: setup.services.worker.probes.job.readiness & false
explicitReady: setup.services.explicit.probes.ready.depends_on & ["explicit.event"]
emptyService: len(setup.services.empty.probes) & 0
