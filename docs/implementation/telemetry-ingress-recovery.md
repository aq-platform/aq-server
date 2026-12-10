# Telemetry refusal after the maintenance bypass (#663)

The maintenance marker was not the only refusal path. Observation ingestion
reauthenticates the node under a row lock. `NodeSubject::lock` converted **every**
error from that check into `Error::Refused`, including lock timeouts during
recovery. That became HTTP 403, although the credential was still valid. VM-time
ingress made the same conversion. A retryable database outage was presented as
a permanent identity refusal.

The batch handler also ignored catalog enrollment errors other than a named
limit. When enrollment timed out, ingestion could acknowledge the batch with
`UnknownSource`, advancing the node cursor and instructing the worker to drop
the source's events. Recovering the server did not undo that acknowledgment.
#663's maintenance bypass did not touch either path.

The change preserves authentication failures, maps database contention and pool
saturation through the existing retryable 503 response, and propagates transient
enrollment failures before batch ingestion. Definitive scope refusals remain
per-source. The worker can replay the identical packet after recovery without
restarting the attempt. Already acknowledged/dropped events are not recreated.

Regression coverage in `it_access::observations` holds the node row as an outage
recovery transaction would to exercise authenticated ingestion directly. A second
test injects a database serialization failure only at source enrollment, leaving
ingestion available so it reproduces the lost-source acknowledgment. Both require
503 with no cursor or event advancement, then accept the same packet after the
failure is removed. The enrollment test also checks replay deduplication and the
`platform.diagnostics` HTTP read. The existing maintenance-marker test remains intact.

The admission middleware now records every observation or terminal-upload HTTP
failure, including authentication, conflict, malformed documents, handler errors,
capacity and deadlines. Successful batch responses containing source refusals
also log each reason. These WARN events enter the same ring read by
`platform.diagnostics`. UUIDs parsed from a request are explicitly labelled
claimed, never authenticated. Before parsing (including an admission refusal),
identities are explicitly unknown; credentials and payload/error text are never
logged. Diagnostic tests cover handler statuses and admission capacity/deadline
failures without a database.

This identifies reproducible repository defects, not a forensic attribution of
the production node/attempt: this sandbox has neither its historical ingress
logs nor worker spool. The previous implementation only logged selected 503
batch failures and counted terminal handler refusals without a diagnostic line,
which explains why absence from `platform.diagnostics` did not rule them out.
