# Plugin dashboard command checks

Use a disposable PostgreSQL 17 database and a Linux checkout with Cargo,
nextest, Python 3 and Node. The example backend and the host stub run locally.
The dashboard tests use real HTTP handlers, temporary plugin directories and a
test dashboard bundle. They exercise the root and subpath configurations.

```sh
eval "$(scripts/test-db)"
cargo nextest run --locked -p aq-server \
  --features project_environments,supervisor_full_access,provider_records,scoped_playbooks \
  --test it_dashboard --test it_playbook --test it_server \
  -E 'test(/^dashboard_plugins::/) | test(/^playbook_bridge::plugins::/) | test(outbox_replay_delivers_each_event_once) | test(actual_protected_engine_host_queues_one_message_and_replays_fixed_event_outbox) | test(every_mounted_route_is_a_command_or_reviewed)'
cargo nextest run --locked -p aq-playbook-host --test catalog -E 'test(/^plugins::/)'
python3 crates/aq-server/tests/fixtures/plugins/example/test_fixture.py
node crates/aq-server/tests/fixtures/plugins/example/test_module.mjs
python3 scripts/check-test-targets.py
python3 scripts/renumber-migrations.py --check
cargo fmt --all --check
```

The command tests check authentication, Owner and project authorization, CSRF,
the startup allowlist and the absence of a child process on refusal. They also
check the command deadline, replay and separation of keys, failure responses
and the absence of dashboard events in the playbook outbox. Check that
discarded events produce a warning naming the plugin, command and count
even for contract-invalid output. A malformed transport response has no
events to discard.

The playbook tests exercise trigger replay after the engine commits an event
before AQ acknowledges it. With project assignments enabled, the driver must
use the same project scope for both deliveries. A changed plugin contract
must leave the saved consumer intact while a pinned run reports the unavailable
plugin. Restoring the matching contract must reactivate the consumer exactly
once without repeating the call.

Verify the paired browser flow separately against disposable listeners using
[the shared example](../specs/0018-plugins.md). The host stub alone cannot
verify routing, rendering, focus or dialog containment. Keep the test package
out of live installations.
