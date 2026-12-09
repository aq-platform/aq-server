# Project supervisor session inspection

The owner bridge resolves `session.events` and `session.usage` by attempt ID,
and `session.operations` by session ID, through retained profiled launches and
source observations. The launch's lifecycle project takes precedence, with the
source observation's project as the fallback for older specifications. Every
matching launch must belong to the supervisor's project.

`dashboard.swarm` remains refused for project supervisors: its projection exposes
global fleet data. It returns HTTP 403 with the typed `supervisor_refused` error,
as do foreign-project inspection reads. `manual_session_refused` is reserved in
this scope gate for hand-started session operations under `/api/manual-agents`.
Global supervisors retain the existing owner bridge behavior.

Regression coverage lives in `supervisor_turns::owner::sessions` in the existing
`it_dashboard` test binary. It covers own-project reads, foreign-project reads,
manual-session mutation refusal, and swarm refusal through command dispatch and
the authenticated bridge. These tests require PostgreSQL. The supervisor-control
unit tests also check exact inspection routes and distinguish manual mutation
refusals from swarm and other scope refusals without a database.
