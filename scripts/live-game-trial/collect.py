from pathlib import Path
import json
import hashlib
import base64
import re
import sys

root = Path(sys.argv[1])


def read(p):
    return json.loads(p.read_bytes())


def sha(p):
    return hashlib.sha256(p.read_bytes()).hexdigest()


out = root / "proof"
out.mkdir(mode=0o700, exist_ok=True)
p = next(root.rglob("validated.json")).parent
proof = read(p / "validated.json")
play = read(p / "play.json")
assert proof["grant"] == sha(p / "play.json")
attempt = play["session"]["attempt_id"]
jobs = [read(f) for f in p.glob("job-*")]
assert jobs and all(j[3] == "empty" and j[4] in ["72", "0"] for j in jobs)
assert not (p / "active").exists()
assert read(p / "last-stop")["snapshot"] == proof["snapshot"] and proof["report"]["ok"]
images = {}
for job in p.glob("job-*"):
    for image in Path(play["stage"]).glob("*/" + job.name[4:] + "/*.png"):
        images[sha(image)] = image
transcripts = [
    f
    for f in root.rglob("*.jsonl")
    if "transcript" in str(f)
    and "assistant" in f.read_text()
    and "tool_use" in f.read_text()
]
assert len(transcripts) == 1, len(transcripts)
raw = transcripts[0].read_text()
files = []
images_seen = []
deltas = []
tries = []
frames = []
events = set()
models = set()
texts = []
tools = []
for line in raw.splitlines():
    a = json.loads(line)
    if a.get("type") == "user":
        content = a["message"]["content"]
        for item in content if isinstance(content, list) else []:
            if item["type"] != "tool_result":
                continue
            result = item.get("content")
            if isinstance(result, str):
                events.update(
                    re.findall(r"gate_opened|collision_blocked|crossed", result)
                )
                if '"changed":' in result:
                    states = dict(
                        re.findall(r'"(crossed|blocked|open)":\s*(true|false)', result)
                    )
                    snapshot = re.search(r'"snapshot":\s*"([a-f0-9]{64})"', result)
                    tries.append(
                        dict(
                            timestamp=a["timestamp"],
                            state=states,
                            snapshot=snapshot.group(1),
                        )
                    )
                deltas.extend(map(int, re.findall(r'"changed":\s*(\d+)', result)))
            if isinstance(result, list):
                for part in result:
                    if part["type"] == "image":
                        assert part["source"]["media_type"] == "image/png"
                        png_bytes = base64.b64decode(
                            part["source"]["data"], validate=True
                        )
                        images_seen.append(hashlib.sha256(png_bytes).hexdigest())
    if a.get("type") != "assistant":
        continue
    m = a["message"]
    models.add(m["model"])
    for item in m["content"]:
        if item["type"] == "tool_use":
            if item["name"] == "Read" and item["input"]["file_path"].endswith(".png"):
                files.append(item["input"]["file_path"])
            if item["name"] == "Bash":
                tools.extend(
                    re.findall(
                        r"aq-worker play (try|clip|stop|events)",
                        item["input"]["command"],
                    )
                )
        if item["type"] == "text":
            texts += re.findall(r"\b\d{6}\b", item["text"])
assert models == {"claude-opus-5-6"}, models
reads = []
for i, t in enumerate(files):
    digest = re.search(
        re.escape(t) + r"[^a-f0-9]+sha256[^a-f0-9]+([0-9a-f]{64})", raw
    ).group(1)
    path = images[digest]
    if path.name.endswith("-sheet.png"):
        parts = sorted(
            x for x in path.parent.glob(path.name[:32] + "-*.png") if x != path
        )
        assert len(parts) >= 2
        frames.extend(sha(x) for x in parts)
    (out / f"{i}.png").write_bytes(path.read_bytes())
    reads.append(dict(digest=digest, contact_sheet=path.name.endswith("-sheet.png")))
assert frames and tries[0]["snapshot"] != tries[-1]["snapshot"] == proof["snapshot"]
assert (
    tries[0]["state"]["crossed"] == "false" and tries[-1]["state"]["crossed"] == "true"
)
assert images_seen == [entry["digest"] for entry in reads]
assert (
    deltas[:2] == [3, 1] and "collision_blocked" in events and "gate_opened" in events
)
assert read(p / "exit.json") == {"success": True}
assert (p / "presented").read_bytes() == b"accepted"
print(attempt, tools, len(reads), deltas)
assert (
    len(reads) >= 3
    and any(x["contact_sheet"] for x in reads)
    and tools.count("try") >= 2
)
assert "events" in tools and "clip" in tools
png = next(p.glob("final-*.png"))
assert sha(png) in proof["media"]
ack = read(p / "presentation.json")
assert ack["attempt_id"] == attempt
data = dict(
    attempt=attempt,
    models=sorted(models),
    tools=tools,
    markers=list(dict.fromkeys(texts)),
    reads=reads,
    tries=tries,
    clip_frames=len(frames),
    pixel_inputs_verified=True,
    events=sorted(events),
    changed_files=deltas,
    grant=proof["grant"],
    snapshot=proof["snapshot"],
    final=sha(png),
    artifact=ack["artifact_ids"][0],
    empty_jobs=len(jobs),
    transcript_sha256=sha(transcripts[0]),
)
receipt = read(root / "receipt.json")
audit = receipt["audit"]
assert audit["attempt"] == attempt == receipt["media"]["binding"]["attempt_id"]
assert (
    audit["boot"] == play["session"]["boot_id"]
    and audit["node"] == play["session"]["node_id"]
)
assert receipt["media"]["input"]["digest"] == "sha256:" + data["final"]
assert receipt["media"]["artifact_id"] == data["artifact"]
assert receipt["summary"] == "Validated source snapshot " + data["snapshot"]
assert receipt["pr"]["pr"]["head_sha"] == audit["checkpoint"]
assert receipt["hold"] == "delivery_evidence_missing"
assert (
    len(data["markers"]) == 2
    and "# first " + data["markers"][0] in (root / "fresh/gate.gd").read_text()
)
if (root / "render.png").exists():
    assert receipt["media"]["variants"]["render"]["digest"] == "sha256:" + sha(
        root / "render.png"
    )
(out / "proof.json").write_text(json.dumps(data, indent=2))
