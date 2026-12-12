# Scoped playbooks S0 vendor pin

The engine is pinned to aq-playbooks protected main commit
`e8b8241f85b75f96251db3a7e8ed68ff84cf15a9`, containing:

- E1, project scopes: PR #28, merge `e8b8241f85b75f96251db3a7e8ed68ff84cf15a9`.
- E2, step references: PR #27, merge `3578580b6dc30a4a46b88a788fc102549a02b689`.
- E3, inspector description: PR #29, merge `04b72b7aa6354106c874f393df26f586b56880e5`.

The replacement tree, source archive and manifest follow the previous vendoring
format. The archive also includes `docs/steps`, which the model embeds with
`include_str!`. `scripts/check-playbook-source.py` verifies the source closure.

The server's existing `scoped_playbooks` feature enables the model's matching
feature through aq-playbook-host. The default build keeps it disabled. Production
code does not yet use project scopes or the explain API. The server integration
test `playbook_contract::vendored_explain_is_callable_from_server` calls both
`describe` and `step_reference` through the host's model re-export.
