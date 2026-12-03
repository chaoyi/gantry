package tests

import "github.com/chaoyi/gantry"

// Each case must fail to unify; `cue vet` reports any case that is accepted.
let svc = {image: "x", probes: {}}
rejected: [string]: true
rejected: {
	setupNameDots:     (gantry.#Setup & {name: "..", input: {}}).name == _|_
	setupNameSlash:    (gantry.#Setup & {name: "a/b", input: {}}).name == _|_
	setupNameUpper:    (gantry.#Setup & {name: "Demo", input: {}}).name == _|_
	serviceNameDots:   (gantry.#Setup & {name: "t", input: "..": svc}).input[".."] == _|_
	serviceNameDot:    (gantry.#Setup & {name: "t", input: "a.b": svc}).input["a.b"] == _|_
	reservedService:   (gantry.#Setup & {name: "t", input: gantry: svc}).input.gantry == _|_
	dstParent:         (gantry.#File & {src: "a", dst: "../a"}).dst == _|_
	dstInnerParent:    (gantry.#File & {src: "a", dst: "a/../../b"}).dst == _|_
	dstAbsolute:       (gantry.#File & {src: "a", dst: "/etc/a"}).dst == _|_
	dstEmpty:          (gantry.#File & {src: "a", dst: ""}).dst == _|_
	dockerfileOutside: (gantry.#BuildDef & {context: ".", dockerfile: "../Dockerfile"}).dockerfile == _|_
	contextScalar:     (gantry.#File & {src: "a", dst: "b", context: "x"}).context == _|_
	contextList:       (gantry.#File & {src: "a", dst: "b", context: [1]}).context == _|_
	probeTimeout:      (gantry.#TcpProbe & {port: 1, timeout: "10 seconds"}).timeout == _|_
	defaultTimeout:    (gantry.#Defaults & {log_probe_timeout: "1h"}).log_probe_timeout == _|_
	backoffInitial:    (gantry.#Backoff & {initial: "0.5s"}).initial == _|_
	restartOnFail:     (gantry.#Service & svc & {restart_on_fail: true}).restart_on_fail == _|_
	unknownField:      (gantry.#Service & svc & {healthcheck: {}}).healthcheck == _|_
}

// Ordinary values still pass.
accepted: {
	setup: (gantry.#Setup & {name: "demo-1", input: {web_app: svc}}).services.web_app.container_name & "demo-1-web_app"
	dst:   (gantry.#File & {src: "a", dst: "conf/{{ env }}.toml"}).dst & "conf/{{ env }}.toml"
}
