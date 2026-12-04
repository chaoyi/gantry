package gantry

import "strings"

// ── Types ──

// Setup and service names become Compose project and service names and
// output directories.
#Name: =~"^[a-z0-9][a-z0-9_-]*$"

// A relative path without "..": joined to a directory, it stays inside it.
#InnerPath: =~"[^./]" & !~"^/" & !~#"(^|/)\.\.(/|$)"#

// A probe timeout as gantry reads it: 100ms, 10s, 2m.
#Duration: =~"^[0-9]+(ms|s|m)$"

// A service: one container that gantry starts and probes. The Compose
// fields pass through to docker-compose.yml as written.
#Service: {
	// Parameters of a reusable service definition, such as its port or a
	// password, for its other fields to refer to. Not emitted.
	config?:            _
	// Defaults to <setup>-<service>.
	container_name?:    string
	image:              #Image
	command?:           string | [...string]
	entrypoint?:        string | [...string]
	user?:              string
	working_dir?:       string
	hostname?:          string
	// The container's environment; Compose's `environment`.
	env?:               {[string]: string}
	// Compose syntax: "5432" publishes on an ephemeral host port. gantry
	// probes over the Compose network and needs none.
	ports?:             [...string]
	// Compose syntax. Relative host paths resolve from the output directory,
	// so a file this service writes is at ./services/<service>/<dst>.
	volumes?:           [...string]
	cap_add?:           [...string]
	cap_drop?:          [...string]
	privileged?:        bool
	labels?:            {[string]: string}
	extra_hosts?:       [...string]
	init?:              bool
	stop_grace_period?: string // Compose duration, e.g. 1m30s.
	// Copied or rendered into the service's output directory,
	// services/<service>/, after its build context.
	files?:             [...#File]
	// Probes that must pass before gantry starts the container, such as
	// "db.ready".
	start_after?:       [...string]
	// Health checks by name. gantry adds "ready", which passes when every
	// probe that counts toward readiness passes, unless the service
	// defines it; a defined "ready" must count toward readiness.
	probes: {
		[string]: #ProbeEntry
		["ready"]: readiness?: true
	}
}

// An image to pull, or a build from a directory.
#Image: string | {build: #BuildDef}

#BuildDef: {
	// Relative to the module root. Copied to services/<service>/ without
	// .cue files, template sources, .git or output/, and built from there.
	context:    string
	dockerfile: #InnerPath // Relative to context.
}

#ProbeEntry: {
	probe:       #Probe
	readiness?:  bool // Defaults to true. False leaves this probe available to explicit references.
	depends_on?: [...string] // Probes whose failure turns this one red too.
}

#Probe: #TcpProbe | #LogProbe | #MetaProbe

// Passes when a TCP connection opens.
#TcpProbe: {
	type:     "tcp"
	host?:    string // Defaults to the service name.
	port:     int & >0 & <=65535
	timeout?: #Duration
}

// The latest line of the container's current run that matches the success
// or failure regex decides the result.
#LogProbe: {
	type:     "log"
	success:  string
	failure?: string
	timeout?: #Duration
}

// Passes when its depends_on pass.
#MetaProbe: {
	type: "meta"
}

// A file or directory to copy, or a template to render.
#File: {
	// Relative to the module root. End it with / to copy a directory.
	src:       string
	// Relative to services/<service>/, or shared/ for a setup's files. It
	// may use the context's variables, as in "config-{{ env }}.toml".
	dst:       #InnerPath
	template?: bool // Render src with Tera, https://keats.github.io/tera/.
	context?:  {...} // Template variables.
}

// A set of probes that converge and reprobe can name.
#Target: {
	probes:      [...string] // As "service.probe".
	depends_on?: [...string] // Targets this one builds on; it is green only while they are.
}

// Unset fields keep gantry's own defaults.
#Defaults: {
	tcp_probe_timeout?: #Duration
	log_probe_timeout?: #Duration
	probe_backoff?:     #Backoff // Between a TCP probe's attempts while the port warms up.
}

#Backoff: {
	initial?:    #Duration
	max?:        #Duration
	multiplier?: number & >0
}

// A named volume; Compose's top-level volumes entry.
#Volume: {
	driver?: string
}

// ── Setup ──
//
// Declare services with local refs ("port" instead of "db.port").
// Qualification prefixes them with the service name. gantry adds each
// service's "ready" probe unless the service defines one.
//
// Usage:
//   gantry.#Setup & {
//       input: { db: ..., app: ... }
//       targets: { integration: probes: ["app.ready"] }
//   }

#Setup: {
	// The Compose project, the output directory output/<name> and the
	// prefix of default container names.
	name: #Name
	// The services as written. "gantry" is the supervisor's compose service.
	input: {[N=string]: #Service & {_service: N & #Name & !="gantry"}}
	// The services with qualified refs: what gantry-cue reads.
	services: (#Qualify & {_name_: name, "input": input}).output
	targets?: {[string]: #Target}
	defaults?: #Defaults
	// Shared files rendered to output/shared/, not belonging to any service.
	// Use for configs that reference multiple services' values.
	files?: [...#File]
	// Named volumes for services' volumes lists.
	volumes?: {[string]: #Volume}
}

// ── Qualify (internal) ──

#Qualify: {
	_name_: string
	input: {[string]: #Service}
	output: {
		for svcName, svc in input {
			"\(svcName)": {
				// Every other field passes through, so new #Service fields need no change here.
				for field, value in svc
				if field != "config" && field != "start_after" && field != "probes" {
					"\(field)": value
				}
				if svc.container_name == _|_ {container_name: "\(_name_)-\(svcName)"}
				if svc.start_after != _|_ {
					start_after: (#QualifyRefs & {name: svcName, refs: svc.start_after}).out
				}
				probes: {
					for pn, pe in svc.probes {
						"\(pn)": {
							probe: pe.probe
							if pe.readiness != _|_ {readiness: pe.readiness}
							if pe.depends_on != _|_ {
								depends_on: (#QualifyRefs & {name: svcName, refs: pe.depends_on}).out
							}
						}
					}
				}
			}
		}
	}
}

#QualifyRefs: {
	name: string
	refs: [...string]
	out: [for r in refs {
		if strings.Contains(r, ".") {r}
		if !strings.Contains(r, ".") {"\(name).\(r)"}
	}]
}
