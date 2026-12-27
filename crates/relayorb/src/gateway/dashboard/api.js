// Shows /openapi.json. Everything goes in as text, never as markup.
const $ = (selector) => document.querySelector(selector);
const theme = localStorage.getItem("relayorb-theme");
if (theme) document.documentElement.dataset.theme = theme;

function el(tag, props = {}, ...children) {
  const node = document.createElement(tag);
  for (const [name, value] of Object.entries(props)) {
    if (name in node) node[name] = value;
    else node.setAttribute(name, value);
  }
  node.append(...children.flat(3).filter(Boolean));
  return node;
}
const text = (tag, value, className = "") => el(tag, { textContent: value, className });
const slug = (name) => name.toLowerCase().replace(/[^a-z0-9]+/g, "-");

let all = null;
const named = (schema) => schema.$ref?.split("/").pop();
const follow = (schema) => (schema.$ref ? all.components.schemas[named(schema)] : schema);
const notNull = (schema) => schema.anyOf?.[0] || schema;

/** Such as "list of Team". */
function kind(schema) {
  if (schema.anyOf) return `${kind(schema.anyOf[0])} or null`;
  if (schema.type === "array") return schema.items.type || schema.items.$ref ? `list of ${kind(schema.items)}` : "list";
  if (schema.additionalProperties) return `${kind(schema.additionalProperties)} by name`;
  return named(schema) || schema.type || "JSON";
}

/** The schema whose fields are worth showing below this one. */
function within(schema) {
  const inner = notNull(schema);
  const found = follow(inner.items || inner.additionalProperties || inner);
  return found?.properties ? found : null;
}

function fields(schema, above = []) {
  const found = within(schema);
  if (!found || above.includes(found)) return null;
  const required = found.required || [];
  return el("dl", { className: "described" }, Object.entries(found.properties).map(([name, property]) => {
    const more = fields(property, [...above, found]);
    return [
      el("dt", {}, text("code", name), text("small", kind(property) + (required.includes(name) ? ", required" : ""))),
      el("dd", {}, property.description || "", more && el("details", {}, text("summary", `Fields of ${name}`), more)),
    ];
  }));
}

function example(schema, name = "", depth = 0) {
  const inner = notNull(schema);
  if (inner.type === "array") return [example(inner.items, name, depth + 1)];
  if (inner.additionalProperties) return { name: example(inner.additionalProperties, "", depth + 1) };
  if (inner.type === "integer") return name.endsWith("_micros") ? 5000000 : name === "expires_ms" ? Date.now() + 30 * 86400000 : 10;
  if (inner.type === "boolean") return true;
  if (inner.type === "string") return EXAMPLES[name] || name || "text";
  const found = follow(inner);
  if (!found?.properties || depth > 2) return {};
  const wanted = Object.keys(found.properties).filter((field) => found.required?.includes(field) || USUAL.includes(field));
  const shown = wanted.length ? wanted : Object.keys(found.properties).slice(0, 2);
  return Object.fromEntries(shown.map((field) => [field, example(found.properties[field], field, depth + 1)]));
}
const USUAL = ["limits", "daily_budget_micros", "allowed_routes", "role", "url", "fallbacks", "expires_ms"];
const EXAMPLES = { name: "alice", role: "member", provider: "openai", model: "gpt-6-luna", allowed_routes: "*", url: "https://mcp.example.com/mcp", routes: "fast", fallbacks: "backup" };

function command(method, path, operation) {
  const who = operation.security ? operation.security[0] && "RELAYORB_KEY" : "RELAYORB_ADMIN_KEY";
  const lines = [`curl ${method === "GET" ? "" : `-X ${method} `}${location.origin}${path}`];
  if (who) lines.push(`-H "Authorization: Bearer $${who}"`);
  const body = operation.requestBody?.content["application/json"].schema;
  if (body && (body.$ref || body.type)) lines.push('-H "Content-Type: application/json"', `-d '${JSON.stringify(example(body), null, 2)}'`);
  return lines.join(" \\\n  ");
}

function copyable(content) {
  const copy = el("button", { type: "button", className: "plain", textContent: "Copy" });
  copy.onclick = async () => {
    await navigator.clipboard.writeText(content).then(() => say("Copied"), () => say("Couldn't copy. Select the text instead."));
  };
  return el("div", { className: "copy" }, el("div", { className: "head" }, text("h3", "Example"), copy), el("pre", { tabIndex: 0, textContent: content }));
}
let saying = 0;
function say(message) {
  $("#said").textContent = message;
  clearTimeout(saying);
  saying = setTimeout(() => { $("#said").textContent = ""; }, 4000);
}

function address(path, method, operation) {
  const upper = method.toUpperCase();
  const body = operation.requestBody?.content["application/json"].schema;
  const answer = Object.entries(operation.responses).find(([status]) => status[0] === "2")[1].content?.["application/json"].schema;
  const section = (title, content) => content && el("section", {}, text("h3", title), content);
  const parameters = (operation.parameters || []).length ? el("dl", { className: "described" }, operation.parameters.map((parameter) => [
    el("dt", {}, text("code", parameter.name), text("small", parameter.in === "path" ? "in the path" : `${parameter.schema.type}, optional`)),
    el("dd", {}, parameter.description || ""),
  ])) : null;
  const who = operation.security ? (operation.security[0] ? "For a key." : "Needs no key.") : operation.description;
  const node = el("details", { className: "address", id: operation.operationId },
    el("summary", {}, text("span", upper, `method ${method}`), text("code", path), text("span", operation.summary, "says")),
    el("div", { className: "about" }, text("p", who, "hint"),
      section("Parameters", parameters),
      body && section("Send", fields(body)),
      answer && section(answer.type === "array" ? "Answer, a list" : "Answer", fields(answer)),
      copyable(command(upper, path, operation))));
  node.words = `${upper} ${path} ${operation.summary} ${operation.tags[0]} ${JSON.stringify(Object.keys((body && within(body)?.properties) || {}))}`.toLowerCase();
  return node;
}

function show() {
  const groups = all.tags.map((tag) => {
    const inside = Object.entries(all.paths).flatMap(([path, methods]) => Object.entries(methods)
      .filter(([, operation]) => operation.tags[0] === tag.name)
      .map(([method, operation]) => address(path, method, operation)));
    return el("section", { className: "panel", id: slug(tag.name) }, el("div", {}, text("h2", tag.name), text("p", tag.description, "hint")), el("div", {}, inside));
  });
  $("#groups").replaceChildren(...groups);
  $("#nav").replaceChildren(...all.tags.map((tag) => el("a", { href: `#${slug(tag.name)}`, textContent: tag.name })));
}

$("#find").oninput = (event) => {
  const words = event.target.value.toLowerCase().split(/\s+/).filter(Boolean);
  let left = 0;
  for (const group of document.querySelectorAll("#groups > section")) {
    const found = [...group.querySelectorAll(".address")].filter((node) => {
      node.hidden = !words.every((word) => node.words.includes(word));
      return !node.hidden;
    }).length;
    group.hidden = !found;
    left += found;
  }
  $("#nothing").hidden = left > 0;
};
$("#menu").onclick = () => {
  const open = $("#app > header").classList.toggle("open");
  $("#menu").setAttribute("aria-expanded", String(open));
};
$("#nav").onclick = () => {
  $("#app > header").classList.remove("open");
  $("#menu").setAttribute("aria-expanded", "false");
};

function jump() {
  const target = location.hash && document.getElementById(location.hash.slice(1));
  if (!target) return;
  if (target.matches("details")) target.open = true;
  target.scrollIntoView();
}
window.onhashchange = jump;
try {
  all = await (await fetch("/openapi.json")).json();
  show();
  jump();
} catch {
  $("#problem").textContent = "The gateway doesn't answer. Check that it's running.";
  $("#problem").hidden = false;
}
