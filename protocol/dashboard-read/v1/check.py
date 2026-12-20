#!/usr/bin/env python3
"""Validate retained synthetic actual-route envelopes; no service connection."""
import json
from copy import deepcopy
from pathlib import Path
import jsonschema

root = Path(__file__).resolve().parent
schema = json.loads((root / "schema.json").read_text())
jsonschema.Draft202012Validator.check_schema(schema)
for name in ("bootstrap", "overview", "sessions", "session", "projects"):
    body = json.loads((root / "fixtures" / f"{name}.json").read_text())
    jsonschema.validate(body, schema)
    assert body["api_version"] == "dashboard-read-1"
    if name == "bootstrap":
        assert all(c["version"] == "1" for c in body["data"]["capabilities"])
        assert body["data"]["product"]["dashboard_digest"] is None
print("5 actual-route synthetic fixtures match dashboard-read-1 schema")

quota_names = ("empty", "nonempty", "partial", "stale", "unknown")
for name in quota_names:
    body = json.loads((root / "fixtures" / f"provider-usage-{name}.json").read_text())
    jsonschema.validate(body, schema)
    assert isinstance(body["data"], list)
valid = json.loads((root / "fixtures" / "provider-usage-nonempty.json").read_text())
for field, value in (("used_percent", -1), ("used_percent", 101), ("state", "surprising"), ("extra", True)):
    invalid = deepcopy(valid)
    invalid["data"][0]["windows"][0][field] = value
    assert not jsonschema.Draft202012Validator(schema).is_valid(invalid), field
# Reset metadata is additive; old fixtures omit it. Null details and zero count
# are distinct from unknown and valid alongside independently timed observations.
for state, count, grants in (("known", 0, []), ("known", 2, None), ("unknown", None, None), ("unavailable", None, None)):
    example = deepcopy(valid)
    reset = example["data"][0]["reset_credits"]
    reset.update(state=state, available_count=count, grants=grants)
    jsonschema.validate(example, schema)
for field, value in (("state", "surprising"), ("available_count", -1), ("extra", True)):
    invalid = deepcopy(valid)
    invalid["data"][0]["reset_credits"][field] = value
    assert not jsonschema.Draft202012Validator(schema).is_valid(invalid), field
# Prepaid credits and the owner's credit preference are additive and separate
# from banked resets: a known zero balance is distinct from an unknown one.
observation = valid["data"][0]["reset_credits"]["observation"]
for credits, reason in (({"state": "known", "has_credits": True, "unlimited": False, "balance": "12.50"}, "active"),
                        ({"state": "known", "has_credits": False, "unlimited": False, "balance": "0"}, "balance_exhausted"),
                        ({"state": "unknown", "has_credits": None, "unlimited": None, "balance": None}, "balance_missing")):
    example = deepcopy(valid)
    example["data"][0]["prepaid_credits"] = dict(credits, observation=observation)
    example["data"][0]["credit_preference"] = {"ends_at": "2026-12-31T00:00:00.000Z", "selection_reason": reason}
    jsonschema.validate(example, schema)
for field, value in (("selection_reason", "surprising"), ("extra", True)):
    invalid = deepcopy(example)
    invalid["data"][0]["credit_preference"][field] = value
    assert not jsonschema.Draft202012Validator(schema).is_valid(invalid), field
print("5 quota examples, reset metadata, prepaid credits and invalid quota fields checked")

# Owner-backed overview with a null decision transition time and exact digest pins.
overview = json.loads((root / "fixtures" / "overview-nonempty.json").read_text())
jsonschema.validate(overview, schema)
assert any(i["kind"] == "decision" and i["since"] is None and i["action"] is None
           for i in overview["data"]["attention"])
# Owner decision 2026-12-09: the list holds what the owner answers. An open
# question names its project, task, text, choices and recommended choice.
assert any(i["kind"] == "question" and i["project"] and i["question"]["task_id"]
           and i["question"]["recommended_choice"] in i["question"]["choices"]
           and i["action"]["kind"] == "question.answer"
           for i in overview["data"]["attention"])
UNLISTED = {"blocked", "failed", "uncertain_operation", "worker_offline", "internal_work"}
assert not any(i["kind"] in UNLISTED for i in overview["data"]["attention"])
assert overview["data"]["counts"]["needs_you"]["value"] == len(overview["data"]["attention"])
assert any(s["source"] == "questions" and s["coverage"]["state"] == "complete"
           for s in overview["data"]["sources"])
assert not any(s["coverage"].get("reason") == "question_owner_not_mounted"
               for s in overview["data"]["sources"])
invalid = deepcopy(overview)
next(i for i in invalid["data"]["attention"] if i["kind"] == "question")["question"]["extra"] = 1
assert not jsonschema.Draft202012Validator(schema).is_valid(invalid)
for revision in ("0", "01", "x", "a" * 64, "sha256:" + "G" * 64):
    invalid = deepcopy(overview)
    invalid["data"]["attention"][0]["subject"]["revision"] = revision
    assert not jsonschema.Draft202012Validator(schema).is_valid(invalid), revision
invalid = deepcopy(overview)
invalid["data"]["attention"][0]["kind"] = "invented_kind"
assert not jsonschema.Draft202012Validator(schema).is_valid(invalid)
bootstrap = json.loads((root / "fixtures" / "bootstrap.json").read_text())
bootstrap["data"]["principal"]["authorization_revision"] = "sha256:" + "a" * 64
assert not jsonschema.Draft202012Validator(schema).is_valid(bootstrap)
print("Owner overview, open questions, null transition time, reference digest pins and strict numeric revisions checked")

# View All: the attention page carries the overview's entries, in order, with the
# overview's per-source coverage; nothing listed is clearable any more.
attention = json.loads((root / "fixtures" / "attention-nonempty.json").read_text())
jsonschema.validate(attention, schema)
items = attention["data"]["items"]
assert attention["data"]["total"]["value"] == len(items) and not attention["data"]["has_more"]
assert not any(i.get("dismissible", False) or i["kind"] in UNLISTED for i in items)
invalid = deepcopy(attention)
invalid["data"]["extra"] = True
assert not jsonschema.Draft202012Validator(schema).is_valid(invalid)
print("Attention page fixture, listed kinds and invalid fields checked")

search = json.loads((root / "fixtures" / "search.json").read_text())
jsonschema.validate(search, schema)
assert {g["type"] for g in search["data"]["groups"]} == {"task", "session", "result", "playbook", "knowledge"}
assert all(g["has_more"] == isinstance(g["next_cursor"], str) for g in search["data"]["groups"])
for revision in ("0", "01", "x", "a" * 64, "sha256:" + "G" * 64):
    invalid = deepcopy(search)
    invalid["data"]["groups"][0]["hits"][0]["ref"]["revision"] = revision
    assert not jsonschema.Draft202012Validator(schema).is_valid(invalid), revision
for field, value in (("type", "unknown"), ("has_more", "true"), ("extra", True)):
    invalid = deepcopy(search)
    invalid["data"]["groups"][0][field] = value
    assert not jsonschema.Draft202012Validator(schema).is_valid(invalid), field
print("Grouped search route fixture and invalid search revisions/types/fields checked")

# Aggregate/search examples include both known-empty and unavailable owners.
for route in ('overview', 'search'):
    for case in ('nonempty', 'empty', 'partial', 'unknown'):
        fixture = json.loads((root / 'fixtures' / f'{route}-{case}.json').read_text())
        jsonschema.validate(fixture, schema)
        sources = fixture['data']['sources']
        if case == 'unknown':
            assert all(s['observation'] is None and s['total']['value'] is None for s in sources)
        if case == 'empty':
            assert any(s['total'] == {'accuracy': 'exact', 'value': 0} for s in sources)
        if case == 'partial':
            assert any(s['coverage']['state'] in ('partial', 'unknown') for s in sources)
        if route == 'search' and case in ('empty', 'unknown'):
            assert all(not g['hits'] and not g['has_more'] and g['next_cursor'] is None for g in fixture['data']['groups'])
        if route == 'overview' and case in ('empty', 'unknown'):
            assert not fixture['data']['attention'] and not fixture['data']['recent_outcomes']
print('8 aggregate/search examples validate with empty and unknown semantics')

# X1/X2 capacity: unknown slot totals stay null, eligibility reasons are closed.
capacity = json.loads((root / "fixtures" / "capacity.json").read_text())
jsonschema.validate(capacity, schema)
assert capacity["data"]["slots"]["total"] == {"accuracy": "unknown", "value": None}
assert {p["state"] for p in capacity["data"]["providers"]} == {"available", "unavailable", "unknown"}
for path, value in ((("nodes", 0, "eligibility", "reasons"), ["invented_reason"]),
                    (("providers", 0, "state"), "surprising"),
                    (("nodes", 0, "extra"), True)):
    invalid = deepcopy(capacity)
    target = invalid["data"]
    for key in path[:-1]:
        target = target[key]
    target[path[-1]] = value
    assert not jsonschema.Draft202012Validator(schema).is_valid(invalid), path
print("Capacity fixture and invalid eligibility/availability fields checked")
for state in ("fresh", "stale", "superseded_boot", "unreported"):
    reported = deepcopy(capacity)
    slots = reported["data"]["nodes"][0]["slots"]
    slots.update(total=12, occupied=7, idle=5)
    slots["availability"] = {
        "state": state, "age_ms": 1000,
        "report": {
            "node_id": reported["data"]["nodes"][0]["node"]["id"],
            "boot_id": "00000000-0000-0000-0000-000000000001",
            "observed_at_ms": 10000,
            "unavailable": [{"slot": n, "code": "local_recovery", "since_ms": 1000} for n in range(1, 8)],
        },
    }
    if state == "unreported":
        slots["availability"].update(age_ms=None, report=None)
    jsonschema.validate(reported, schema)
reported["data"]["nodes"][0]["slots"]["availability"]["state"] = "invented"
assert not jsonschema.Draft202012Validator(schema).is_valid(reported)
print("Node slot journal coverage, recovery reasons and invalid coverage state checked")

# F5 question inbox (question-inbox-1): pending items carry no answer fields;
# answered items carry all of them and a closed delivery route.
validator = jsonschema.Draft202012Validator(schema)
for name, state in (("question-inbox-open", "pending"), ("question-inbox-closed", "answered")):
    page = json.loads((root / "fixtures" / f"{name}.json").read_text())
    validator.validate(page)
    assert page["api_version"] == "question-inbox-1" and page["items"]
    for item in page["items"]:
        assert item["kind"] == "question" and item["state"] == state
        answered = (item["answer"], item["answered_at_ms"], item["delivery"])
        if state == "pending":
            assert answered == (None, None, None) and item["decision_revision"] == "1"
        else:
            assert None not in answered and item["decision_revision"] != "1"
            assert item["delivery"]["kind"] in ("wait", "task_mail")
detail = json.loads((root / "fixtures" / "question-detail.json").read_text())
validator.validate(detail)
assert detail["item"]["state"] == "answered"
closed = json.loads((root / "fixtures" / "question-inbox-closed.json").read_text())
assert {i["delivery"]["kind"] for i in closed["items"]} == {"wait", "task_mail"}
for path, value in ((("items", 0, "state"), "expired"),
                    (("items", 0, "decision_revision"), "0"),
                    (("items", 0, "delivery"), {"kind": "task_mail"}),
                    (("items", 0, "delivery"), {"kind": "discord"}),
                    (("items", 0, "question"), ""),
                    (("items", 0, "extra"), True),
                    (("api_version",), "review-inbox-1")):
    invalid = deepcopy(closed)
    target = invalid
    for key in path[:-1]:
        target = target[key]
    target[path[-1]] = value
    assert not validator.is_valid(invalid), path
bootstrap = json.loads((root / "fixtures" / "bootstrap.json").read_text())
names = {c["name"] for c in bootstrap["data"]["capabilities"]}
assert {"questions.read", "questions.answer", "questions.dismiss"} <= names
assert {"tasks.comments.read", "tasks.comments.write"} <= names
print("Question inbox open/closed/detail fixtures and invalid question fields checked")

# Swarm read: machines group worker nodes; states and hold codes are closed.
swarm = json.loads((root / "fixtures" / "swarm.json").read_text())
jsonschema.validate(swarm, schema)
assert swarm["data"]["machines"][0]["load"]["source"] == "windows_host"
assert [m["load"]["cpu_avg_15m_bps"] is None for m in swarm["data"]["machines"]] == [False, True]
for path, value in ((("machines", 0, "state"), "sleeping"),
                    (("machines", 0, "extra"), True)):
    invalid = deepcopy(swarm)
    target = invalid["data"]
    for key in path[:-1]:
        target = target[key]
    target[path[-1]] = value
    assert not jsonschema.Draft202012Validator(schema).is_valid(invalid), path
# Allocation is additive: old nodes omit it, while known zero and busy counts
# remain distinguishable even with identical worker-reported scheduling holds.
for compute, manual in ((0, 0), (1, 0), (0, 1), (2, 3)):
    example = deepcopy(swarm)
    node = example["data"]["machines"][0]["nodes"][0]
    node["allocation"] = {"schema_version": 1, "compute_claims": compute,
                          "manual_sessions": manual, "observed_at": "2026-12-07T00:00:00.000Z"}
    jsonschema.validate(example, schema)
for field, value in (("compute_claims", -1), ("manual_sessions", -1), ("extra", True)):
    invalid = deepcopy(example)
    invalid["data"]["machines"][0]["nodes"][0]["allocation"][field] = value
    assert not jsonschema.Draft202012Validator(schema).is_valid(invalid), field
print("swarm fixture, allocation counts and invalid cases checked")

# Supervisor activity: closed activity/freshness/source enums, bounded names-only actions.
activity = json.loads((root / "fixtures" / "supervisor-activity.json").read_text())
jsonschema.validate(activity, schema)
assert activity["api_version"] == "supervisor-activity-1"
for path, value in ((("activity",), "typing"),
                    (("freshness",), "warm"),
                    (("source",), "terminal"),
                    (("tool_name",), "gh pr comment --body x"),
                    (("recent_actions", 0, "outcome"), "pending"),
                    (("recent_actions", 0, "params"), {}),
                    (("recent_actions",), [activity["recent_actions"][0]] * 11),
                    (("terminal_tail",), "")):
    invalid = deepcopy(activity)
    target = invalid
    for key in path[:-1]:
        target = target[key]
    target[path[-1]] = value
    assert not jsonschema.Draft202012Validator(schema).is_valid(invalid), path
print("supervisor activity fixture and 8 invalid cases checked")

# Supervisor inbox: closed sender kinds, separate delivery and acknowledgment,
# bounded inline bodies with an explicit truncation flag, no URLs.
inbox = json.loads((root / "fixtures" / "supervisor-inbox.json").read_text())
jsonschema.validate(inbox, schema)
assert inbox["api_version"] == "supervisor-inbox-1"
for item in inbox["items"]:
    assert item["read"] == (item["acknowledgment"]["state"] == "read")
    assert item["body_truncated"] == (item["body_next_offset"] is not None)
    assert len(item["body"].encode()) <= 2048
for path, value in ((("items", 0, "sender", "kind"), "robot"),
                    (("items", 0, "delivery", "state"), "read"),
                    (("items", 0, "acknowledgment", "state"), "delivered"),
                    (("items", 0, "body_url"), "/api/x"),
                    (("items", 0, "sender", "component"), "Not A Component"),
                    (("items", 0, "body"), "x" * 2049),
                    (("items",), [inbox["items"][0]] * 101)):
    invalid = deepcopy(inbox)
    target = invalid
    for key in path[:-1]:
        target = target[key]
    target[path[-1]] = value
    assert not jsonschema.Draft202012Validator(schema).is_valid(invalid), path
body = json.loads((root / "fixtures" / "supervisor-inbox-body.json").read_text())
jsonschema.validate(body, schema)
truncated = next(i for i in inbox["items"] if i["body_truncated"])
assert body["message_id"] == truncated["message_id"] and body["offset"] == truncated["body_next_offset"]
assert body["offset"] + len(body["body"].encode()) == body["body_bytes"] and body["next_offset"] is None
for field, value in (("next_offset", -1), ("url", "/api/x"), ("body", "x" * 16385)):
    invalid = deepcopy(body)
    invalid[field] = value
    assert not jsonschema.Draft202012Validator(schema).is_valid(invalid), field
print("supervisor inbox fixtures and 10 invalid cases checked")
