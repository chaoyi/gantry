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

#Service: {
	config?:            _ // Template parameters for reusable services; not emitted.
	container_name?:    string
	image:              #Image
	command?:           string | [...string]
	entrypoint?:        string | [...string]
	user?:              string
	working_dir?:       string
	hostname?:          string
	env?:               {[string]: string}
	ports?:             [...string] // Compose syntax: "5432" publishes on an ephemeral host port.
	volumes?:           [...string]
	cap_add?:           [...string]
	cap_drop?:          [...string]
	privileged?:        bool
	labels?:            {[string]: string}
	extra_hosts?:       [...string]
	init?:              bool
	stop_grace_period?: string // Compose duration, e.g. 1m30s.
	files?:             [...#File]
	start_after?:       [...string]
	probes: {
		[string]: #ProbeEntry
		["ready"]: readiness?: true
	}
}

#Image: string | {build: #BuildDef}

#BuildDef: {
	context:    string
	dockerfile: #InnerPath // Relative to context.
}

#ProbeEntry: {
	probe:       #Probe
	readiness?:  bool // Defaults to true. False leaves this probe available to explicit references.
	depends_on?: [...string]
}

#Probe: #TcpProbe | #LogProbe | #MetaProbe

#TcpProbe: {
	type:     "tcp"
	host?:    string // Defaults to the service name.
	port:     int & >0 & <=65535
	timeout?: #Duration
}

#LogProbe: {
	type:     "log"
	success:  string
	failure?: string
	timeout?: #Duration
}

#MetaProbe: {
	type: "meta"
}

#File: {
	src:       string
	dst:       #InnerPath
	template?: bool
	context?:  {...} // Template variables.
}

#Target: {
	probes:      [...string]
	depends_on?: [...string]
}

#Defaults: {
	tcp_probe_timeout?: #Duration
	log_probe_timeout?: #Duration
	probe_backoff?:     #Backoff
}

#Backoff: {
	initial?:    #Duration
	max?:        #Duration
	multiplier?: number & >0
}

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
	name: #Name
	// "gantry" is the supervisor's compose service.
	input: {[N=string]: #Service & {_service: N & #Name & !="gantry"}}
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

#QualifyRef: {
	name: string
	ref:  string
	out:  string
	if strings.Contains(ref, ".") {out: ref}
	if !strings.Contains(ref, ".") {out: "\(name).\(ref)"}
}

#QualifyRefs: {
	name: string
	refs: [...string]
	out: [for r in refs {(#QualifyRef & {"name": name, "ref": r}).out}]
}
