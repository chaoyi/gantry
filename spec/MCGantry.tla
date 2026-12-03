------------------------------ MODULE MCGantry ------------------------------
EXTENDS Gantry, TLC

\* app.http stays dependent on db.ready (which needs db.port).
\* cache.ready gates a cold app start and has no runtime edge to the app.
Graph ==
    LET svcs == {"db", "cache", "app"} IN
    [services |-> svcs, probes |-> {"db.port", "db.ready", "cache.ready", "app.http"},
     owner |-> ("db.port" :> "db") @@ ("db.ready" :> "db")
               @@ ("cache.ready" :> "cache") @@ ("app.http" :> "app"),
     deps |-> ("db.port" :> {}) @@ ("db.ready" :> {"db.port"})
              @@ ("cache.ready" :> {}) @@ ("app.http" :> {"db.ready"}),
     gates |-> ("db" :> {}) @@ ("cache" :> {}) @@ ("app" :> {"db.ready", "cache.ready"}),
     target |-> {"app.http"}, logs |-> {"db.ready", "cache.ready"},
     initial |-> SUBSET svcs, requests |-> 1, canReplace |-> FALSE, maxBoot |-> 3, budget |-> 2]

\* Two calls on one service expose delayed completions, reused green verdicts,
\* current-boot queries of retained output, and external incarnation changes.
Epochs ==
    [services |-> {"app"}, probes |-> {"app.log"}, owner |-> ("app.log" :> "app"),
     deps |-> ("app.log" :> {}), gates |-> ("app" :> {}), target |-> {"app.log"},
     logs |-> {"app.log"}, initial |-> {{}, {"app"}}, requests |-> 2,
     canReplace |-> TRUE, maxBoot |-> 5, budget |-> 2]

\* An independent oracle for the concrete graph, written without Plan/Close.
ConditionalStartupScope ==
    IF Model = Graph /\ request > 0
    THEN /\ {"app.http", "db.ready", "db.port"} \subseteq Scope
         /\ ("cache.ready" \in Scope) =
            (mode = "converge" /\ "app" \notin entryRunning /\ "app" \notin Issued)
    ELSE TRUE

LatestCurrentLogWins ==
    \A t \in flights : t.probe \in Model.logs =>
        LET b == t.boot IN \A first, last \in {"ready", "fatal"} :
            Latest(<<Signal(b - 1, "ready"), Signal(b, first), Signal(b, last), Signal(b, "noise")>>, b)
                = Signal(b, last)

\* Reachability witnesses. The runner checks each negation for a specific
\* counterexample using the unmutated model, including a completed happy path.
NoColdReady == ~(entryRunning = {} /\ outcome = "ready" /\ Issued = Services)
NoWarmReady == ~(mode = "converge" /\ "app" \in entryRunning /\ "cache" \notin running
                 /\ commands["cache"] = 0 /\ outcome = "ready")
NoColdReadyAfterGateExit == ~(entryRunning = {} /\ "app" \in running /\ "cache" \notin running
                              /\ Issued = Services /\ outcome = "ready")
NoOverlappingStarts == ~( {"db", "cache"} \subseteq starting )
NoOverlappingProbes == ~(\E a, b \in flights : Owner(a.probe) /= Owner(b.probe))
NoReadyAfterMiss == ~(mode = "converge" /\ sawMiss /\ outcome = "ready")
NoDeadlineWithWork == ~(outcome = "deadline" /\ flights /= {})
NoCheckReady == ~(mode = "check" /\ outcome = "ready")
NoMissingDiagnosis == ~(outcome = "failed" /\ cause.why = "missing")
NoStartDiagnosis == ~(outcome = "failed" /\ cause.why = "start error")
NoFatalDiagnosis == ~(outcome = "failed" /\ cause.why = "fatal probe")
NoNegativeCheck == ~(mode = "check" /\ cause.why = "not ready")
NoProbeTimeout == ~(outcome = "failed" /\ cause.why = "probe timeout" /\ elapsed < Model.budget)
NoReplacementDiagnosis == ~(outcome = "failed" /\ cause.why = "replacement")
NoExitDiagnosis == ~(outcome = "failed" /\ cause.why = "exit")
NoGreenAfterFatalOnSameBoot ==
    \A b \in 1..Model.maxBoot :
        []((request = 1 /\ cause.why = "fatal probe" /\ boot["app"] = b) =>
           []~(request = 2 /\ outcome = "ready" /\ boot["app"] = b))

=============================================================================
