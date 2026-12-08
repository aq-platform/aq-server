# Authored playbook calls in the vendored runner

AQ Server consumes aq-playbooks protected main `5a841a3a1504796d424d91667daddd34ec11c617`. The release contains the authored wait-mode call compiler, simulator stubs and the tested caller and callee examples. Crate versions remain at 0.2.0. This pin introduces no server catalog binding or callable source.

The archive uses the path list from the previous `7e1d8b9` release. Its SHA-256 is `880a9e39625b5fe12b3b97ee9697aa1143225cc01252e69689b83ead01fdba52`. The [source manifest](../../vendor/aq-playbooks-source-0.2.0-5a841a3.json) records the archive command, modes, sizes and hashes of all 501 files. Run `python3 scripts/check-playbook-source.py` to verify the working tree.
