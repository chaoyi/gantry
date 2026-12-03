------------------------------- MODULE Gantry -------------------------------
EXTENDS Naturals, Sequences

CONSTANTS Model, Fault
Services == Model.services
Probes == Model.probes
Owner(p) == Model.owner[p]
Deps(p) == Model.deps[p]
Gates(s) == Model.gates[s]
Owners(P) == {Owner(p) : p \in P}
Modes == {"converge", "check"}
Outcomes == {"idle", "pending", "ready", "failed", "deadline"}
ProbeCauses == {"fatal probe", "not ready", "probe timeout"}
HardCauses == {"missing", "exit", "replacement", "start error"} \cup ProbeCauses
Cause(why, who) == [why |-> why, who |-> who]
NoCause == Cause("none", "")
Stamp(r, b) == [request |-> r, boot |-> b]
Empty == Stamp(0, 0)

\* Close under readiness edges and the startup gates of just the named services.
RECURSIVE Close(_, _)
Close(P, gated) ==
    LET next == P \cup UNION {Deps(p) : p \in P}
                  \cup UNION {Gates(s) : s \in Owners(P) \cap gated}
    IN IF next = P THEN P ELSE Close(next, gated)

Readiness == Close(Model.target, {})
Plan(mode, entry, issued) ==
    LET gates == CASE Fault = "skip gates" -> {}
                   [] Fault = "always gates" -> Services
                   [] mode = "converge" -> Services \ (entry \cup issued)
                   [] OTHER -> {}
    IN Close(Model.target, gates)

VARIABLES request, mode, outcome, cause, elapsed,
          running, boot, entryRunning, commands, starting,
          green, flights, sawMiss

vars == <<request, mode, outcome, cause, elapsed,
          running, boot, entryRunning, commands, starting,
          green, flights, sawMiss>>

Pending == outcome = "pending"
Answered == outcome \in {"ready", "failed", "deadline"}
Issued == {s \in Services : commands[s] > 0}
Scope == Plan(mode, entryRunning, Issued)
Needed == Owners(Scope)
Green(p) == green[p] /= Empty
GreenSet(P) == \A p \in P : Green(p)
Current(p) == green[p] = Stamp(request, boot[Owner(p)]) /\ Owner(p) \in running

\* Clear successful evidence, including probes downstream by readiness edges.
Clear(P) == [p \in Probes |-> IF Close({p}, {}) \cap P /= {} THEN Empty ELSE green[p]]
Token(p) == [probe |-> p, request |-> request, boot |-> boot[Owner(p)]]

Init ==
    /\ request = 0 /\ mode = "check" /\ outcome = "idle"
    /\ cause = NoCause /\ elapsed = 0
    /\ running \in Model.initial /\ boot = [s \in Services |-> 1]
    /\ entryRunning = {} /\ commands = [s \in Services |-> 0] /\ starting = {}
    /\ green = [p \in Probes |-> Empty] /\ flights = {} /\ sawMiss = FALSE

CanStart(m) == m = "converge" \/ Fault = "check starts"

Begin(m) ==
    /\ ~Pending /\ request < Model.requests
    /\ LET scope == Plan(m, running, {})
           missing == Owners(scope) \ running
           fail == ~CanStart(m) /\ missing /= {}
       IN /\ outcome' = IF fail THEN "failed" ELSE "pending"
          /\ cause' = IF fail THEN Cause("missing", CHOOSE s \in missing : TRUE) ELSE NoCause
          /\ green' = IF Fault = "reuse green" THEN green ELSE Clear(scope)
    /\ request' = request + 1 /\ mode' = m /\ elapsed' = 0
    /\ entryRunning' = running /\ commands' = [s \in Services |-> 0]
    /\ starting' = {} /\ sawMiss' = FALSE
    \* A cancelled request may still deliver an old callback.
    /\ UNCHANGED <<running, boot, flights>>

IssueStart(s) ==
    /\ Pending /\ CanStart(mode) /\ s \in Needed \ (running \cup starting)
    /\ ((s \notin entryRunning /\ commands[s] = 0) \/
        (Fault = "repair exit" /\ commands[s] < 2))
    /\ (GreenSet(Gates(s)) \/ Fault = "early start")
    /\ (Fault /= "serialize" \/ starting = {})
    /\ commands' = [commands EXCEPT ![s] = @ + 1]
    /\ starting' = starting \cup {s}
    /\ UNCHANGED <<request, mode, outcome, cause, elapsed, running, boot,
                   entryRunning, green, flights, sawMiss>>

FinishStart(s, ok) ==
    /\ Pending /\ s \in starting
    /\ starting' = starting \ {s}
    /\ IF ok THEN /\ running' = running \cup {s}
                  /\ boot' = [boot EXCEPT ![s] = @ + 1]
                  /\ UNCHANGED <<outcome, cause>>
             ELSE /\ outcome' = "failed" /\ cause' = Cause("start error", s)
                  /\ UNCHANGED <<running, boot>>
    /\ UNCHANGED <<request, mode, elapsed, entryRunning, commands, green, flights, sawMiss>>

\* An observed exit, or a changed incarnation between two Docker observations.
\* A gate-only branch can drop out of Scope once its consumer's start was issued.
ObserveRuntime(s, what) ==
    /\ s \in running /\ request > 0
    /\ Pending \/ request < Model.requests
    /\ what = "exit" \/ (Model.canReplace /\ boot[s] < Model.maxBoot - 1)
    /\ running' = IF what = "exit" THEN running \ {s} ELSE running
    /\ boot' = IF what = "replacement" THEN [boot EXCEPT ![s] = @ + 1] ELSE boot
    /\ green' = Clear({p \in Probes : Owner(p) = s})
    /\ IF Pending /\ s \in Needed /\ ~(Fault = "repair exit" /\ what = "exit")
       THEN /\ outcome' = "failed" /\ cause' = Cause(what, s)
       ELSE UNCHANGED <<outcome, cause>>
    /\ UNCHANGED <<request, mode, elapsed, entryRunning, commands, starting, flights, sawMiss>>

CanProbe(p) ==
    /\ Pending /\ p \in Scope /\ Owner(p) \in running
    /\ ~Green(p) /\ GreenSet(Deps(p))

Dispatch(p) ==
    /\ CanProbe(p) /\ Token(p) \notin flights
    /\ (Fault /= "serialize" \/ flights = {})
    /\ flights' = flights \cup {Token(p)}
    /\ UNCHANGED <<request, mode, outcome, cause, elapsed, running, boot,
                   entryRunning, commands, starting, green, sawMiss>>

Signal(b, kind) == [boot |-> b, kind |-> kind]

\* Inputs are ordered by emission. A current log query can encounter retained
\* output from a prior boot even when its worker token is perfectly fresh.
Samples(t) ==
    LET ready == Signal(t.boot, "ready")
        fatal == Signal(t.boot, "fatal")
        noise == Signal(t.boot, "noise")
        old == Signal(t.boot - 1, "ready")
        basic == {<<>>, <<ready>>, <<fatal>>}
    IN IF t.probe \in Model.logs
       THEN basic \cup {<<old, noise>>, <<old, fatal>>, <<ready, fatal, noise>>, <<fatal, ready, noise>>}
       ELSE basic

Latest(signals, b) ==
    LET matches == SelectSeq(signals, LAMBDA x : x.kind /= "noise" /\
                                                (x.boot = b \/ Fault = "all logs"))
    IN IF Len(matches) = 0 THEN Signal(b, "miss")
       ELSE matches[IF Fault = "first log" THEN 1 ELSE Len(matches)]

\* A readiness miss releases the worker for a retry during Converge. Reprobe
\* returns its one observation. A probe's own time limit may expire first.
Deliver(t, sample) ==
    LET p == t.probe
        eligible == CanProbe(p) /\ (t = Token(p) \/ Fault = "accept late")
        missed == eligible /\ sample.kind = "miss"
        why == CASE sample.kind = "fatal" -> "fatal probe"
                 [] sample.kind = "timeout" -> "probe timeout"
                 [] missed /\ mode = "check" /\ Fault /= "retry check" -> "not ready"
                 [] missed /\ Fault = "bail on miss" -> "miss"
                 [] OTHER -> "none"
    IN /\ t \in flights
       /\ flights' = flights \ {t}
       /\ green' = IF eligible /\ sample.kind = "ready"
                   THEN [green EXCEPT ![p] = Stamp(t.request, sample.boot)]
                   ELSE green
       /\ IF eligible /\ why /= "none"
          THEN /\ outcome' = "failed" /\ cause' = Cause(why, p)
          ELSE UNCHANGED <<outcome, cause>>
       /\ sawMiss' = (sawMiss \/ missed)
       /\ elapsed' = IF missed /\ Fault = "reset deadline" THEN 0 ELSE elapsed
       /\ UNCHANGED <<request, mode, running, boot, entryRunning, commands, starting>>

ReportReady ==
    /\ Pending /\ GreenSet(Readiness) /\ outcome' = "ready"
    /\ UNCHANGED <<request, mode, cause, elapsed, running, boot, entryRunning,
                   commands, starting, green, flights, sawMiss>>

Tick ==
    /\ Pending /\ elapsed' = elapsed + 1
    /\ outcome' = IF elapsed' = Model.budget THEN "deadline" ELSE outcome
    /\ UNCHANGED <<request, mode, cause, running, boot, entryRunning,
                   commands, starting, green, flights, sawMiss>>

Next ==
    \/ \E m \in Modes : Begin(m)
    \/ \E s \in Services : IssueStart(s) \/ (\E ok \in BOOLEAN : FinishStart(s, ok))
    \/ \E s \in Services, what \in {"exit", "replacement"} : ObserveRuntime(s, what)
    \/ \E p \in Probes : Dispatch(p)
    \/ \E t \in flights : (\E signals \in Samples(t) : Deliver(t, Latest(signals, t.boot)))
                           \/ Deliver(t, Signal(t.boot, "timeout"))
    \/ ReportReady \/ Tick
    \/ ~Pending /\ UNCHANGED vars

\* Time advances even if every worker hangs or every retry misses.
Spec == Init /\ [][Next]_vars /\ WF_vars(Tick)

TypeOK ==
    /\ request \in 0..Model.requests /\ mode \in Modes /\ outcome \in Outcomes
    /\ cause \in [why : HardCauses \cup {"none", "miss"}, who : Services \cup Probes \cup {""}]
    /\ elapsed \in 0..Model.budget /\ running \subseteq Services
    /\ boot \in [Services -> 1..Model.maxBoot] /\ entryRunning \subseteq Services
    /\ commands \in [Services -> 0..2] /\ starting \subseteq Issued
    /\ green \in [Probes -> [request : 0..Model.requests, boot : 0..Model.maxBoot]]
    /\ \A t \in flights : t \in [probe : Probes, request : 1..Model.requests, boot : 1..Model.maxBoot]
    /\ sawMiss \in BOOLEAN

NoStaleGreen ==
    \A p \in Probes : Green(p) =>
        /\ Owner(p) \in running /\ green[p].boot = boot[Owner(p)]
        /\ (p \in Scope => green[p].request = request)

GreenImpliesDepsGreen == \A p \in Probes : Green(p) => GreenSet(Deps(p))

AuthorizedCommands ==
    \A s \in Issued : mode = "converge" /\ s \notin entryRunning /\ commands[s] = 1

DiagnosedFailure ==
    /\ IF outcome = "failed"
       THEN /\ cause.why \in HardCauses
            /\ cause.who \in IF cause.why \in ProbeCauses THEN Probes ELSE Services
            /\ (cause.why = "not ready" => mode = "check")
       ELSE cause = NoCause
    /\ (outcome = "deadline") = (elapsed = Model.budget)

StartRespectsGates ==
    [][\A s \in Services : (request' = request /\ commands'[s] > commands[s]) =>
          Pending /\ s \in Needed /\ \A p \in Gates(s) : Current(p)]_vars

ReadyHasEvidence ==
    [][(Pending /\ outcome' = "ready") => \A p \in Readiness : Current(p)]_vars

LateCallbacksAreInert ==
    [][\A t \in flights \ flights' : (t.request /= request \/ t.boot /= boot[Owner(t.probe)]) =>
           UNCHANGED <<outcome, cause, green, elapsed>>]_vars

CheckSamplesOnce ==
    [][(mode = "check" /\ Pending /\ ~sawMiss /\ sawMiss') =>
           outcome' = "failed" /\ cause'.why = "not ready"]_vars

StickyAnswer ==
    [][(Answered /\ request' = request) => UNCHANGED <<outcome, cause>>]_vars

IncarnationChangeFails ==
    [][\A s \in Needed \cap running :
           (Pending /\ (s \notin running' \/ boot'[s] /= boot[s])) =>
               outcome' = "failed" /\ cause'.who = s
               /\ cause'.why = (IF s \in running' THEN "replacement" ELSE "exit")]_vars

\* This checks scheduling as an enabled action, including while peers are busy.
ParallelDispatch ==
    /\ \A s \in Needed \ (entryRunning \cup running \cup Issued) :
           (Pending /\ mode = "converge" /\ GreenSet(Gates(s))) => ENABLED IssueStart(s)
    /\ \A p \in Scope : (CanProbe(p) /\ Token(p) \notin flights) => ENABLED Dispatch(p)

RequestTerminates ==
    \A r \in 1..Model.requests : (request = r /\ Pending) ~> (request = r /\ Answered)

=============================================================================
