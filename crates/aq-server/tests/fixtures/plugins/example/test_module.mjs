// Direct module contract check with a host stub; this is not a browser test.
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
const source = await readFile(new URL("./dashboard/index.js", import.meta.url), "utf8");
const { register } = await import(`data:text/javascript;base64,${Buffer.from(source).toString("base64")}`);
let values = [], cursor = 0, action, page, received, closed = false, route;
const host = {
  react: {
    createElement: (type, props, ...children) => ({ type, props, children }),
    useState: initial => {
      const index = cursor++;
      if (!(index in values)) values[index] = typeof initial === "function" ? initial() : initial;
      return [values[index], value => { values[index] = value; }];
    },
  },
  slots: { workAction: spec => { action = spec; }, page: spec => { page = spec; } },
  commands: { call: async (...args) => {
    received = args;
    return { kind: "outcome", outcome: "ok", output: { title: "Fixture AQ-23" } };
  } },
  navigate: to => { route = to; },
};
register(host);
assert.equal(action.id, "lookup");
assert.equal(action.label, "Look up reference");
assert.equal(page.path, "lookup");
assert.equal(page.title, "Example lookup");
assert.equal(page.nav, true);
const ctx = { project: { id: "disposable-project" }, close: () => { closed = true; } };
const component = action.render(ctx);
let tree = component.type(component.props);
await tree.props.onSubmit({ preventDefault() {} });
assert.deepEqual(received.slice(0, 2), ["ext.example.lookup", { reference: "AQ-23" }]);
assert.equal(received[2].projectId, ctx.project.id);
assert.ok(received[2].idempotencyKey);
cursor = 0;
tree = component.type(component.props);
assert.ok(JSON.stringify(tree).includes("Fixture AQ-23"));
tree.children.at(-1).props.onClick();
assert.equal(closed, true);
assert.deepEqual(route, { to: "plugin", path: "lookup/AQ-23" });
// Fresh registration, no dialog state: the route subpath renders independently.
values = [];
register(host);
assert.ok(JSON.stringify(page.render({ project: null, subpath: "AQ-23" })).includes("Reference: AQ-23"));
console.log("example module host-stub contract passed (not a browser run)");
