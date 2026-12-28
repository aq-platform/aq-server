## Carry cases across a command contract change

When validation names a case and a missing return fact, supply that fact rather
than retiring the example. Keep its name, start, existing facts, and expectations.
For example, from the authoring workspace:

```sh
python3 carry-cases.py previous/cases/01-example.json --command work.read --outcome observed --facts '{"project_facts":{"longest_check_wait_ms":3600000}}'
aq-playbooks try cases/01-example.json
aq-playbooks save
```

The helper copies the previous case into cases/ and adds only the facts you
supply. It also supports previous/children/<name>/cases/<file>.json. Repeat for
each affected case with values appropriate to its situation. For a case already
in cases/, add the facts directly to the matching returns' output. The server
replays the carried fixture against the new contract and retains its original
expectations; changed existing facts or expectations still require the normal
behaviour comparison. Inspect every named missing path, including nested facts.
If the situation is deliberately obsolete, retirement through accepted owner
feedback remains available. A contract change alone is not a reason to retire it.
