// Plain ES module: React and UI come exclusively from the AQ host.
export function register(host) {
  const { createElement: h, useState } = host.react;
  function Lookup({ ctx }) {
    const [reference, setReference] = useState("AQ-23");
    const [result, setResult] = useState(null);
    const [key] = useState(() => crypto.randomUUID());
    async function submit(event) {
      event.preventDefault();
      setResult(await host.commands.call("ext.example.lookup", { reference }, {
        projectId: ctx.project?.id, idempotencyKey: key,
      }));
    }
    const title = result?.kind === "outcome" && result.outcome === "ok"
      ? result.output.title : null;
    return h("form", { onSubmit: submit },
      h("label", null, "Reference", h("input", {
        value: reference, onChange: e => setReference(e.target.value),
      })),
      h("button", { type: "submit" }, "Look up"),
      title && h("p", { role: "status" }, title),
      result && !title && h("p", { role: "alert" }, "Lookup unavailable"),
      title && h("button", { type: "button", onClick: () => {
        ctx.close();
        host.navigate({ to: "plugin", path: `lookup/${encodeURIComponent(reference)}` });
      } }, "Open lookup"));
  }
  host.slots.workAction({
    id: "lookup", label: "Look up reference", render: ctx => h(Lookup, { ctx }),
  });
  host.slots.page({
    path: "lookup", title: "Example lookup", nav: true,
    render: ctx => h("section", null,
      h("h1", null, "Example lookup"),
      h("p", null, ctx.subpath ? `Reference: ${decodeURIComponent(ctx.subpath)}` : "Choose a reference")),
  });
}
