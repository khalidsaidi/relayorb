const $ = (selector, root = document) => root.querySelector(selector);
const DAY = 86400000;
const path = (...parts) => parts.map(encodeURIComponent).join("/");
let adminKey = sessionStorage.getItem("relayorb-admin") || "";
let me = null;
let data = null; // The overview, which most pages build on.

// ---------------------------------------------------------------- building blocks

// Everything from the server goes in as text, never as markup.
function el(tag, props = {}, ...children) {
  const node = document.createElement(tag);
  for (const [name, value] of Object.entries(props)) {
    if (value === undefined || value === null) continue;
    if (name in node && !name.startsWith("aria")) node[name] = value;
    else node.setAttribute(name, value);
  }
  node.append(...children.flat(3).filter((child) => child !== null && child !== undefined && child !== false));
  return node;
}
function svg(tag, attributes, ...children) {
  const node = document.createElementNS("http://www.w3.org/2000/svg", tag);
  for (const [name, value] of Object.entries(attributes)) node.setAttribute(name, value);
  node.append(...children);
  return node;
}
function usd(micros) {
  const dollars = micros / 1e6;
  const digits = dollars !== 0 && Math.abs(dollars) < 0.1 ? 6 : 2;
  return dollars.toLocaleString("en-US", { style: "currency", currency: "USD", minimumFractionDigits: 2, maximumFractionDigits: digits });
}
const count = (value) => value.toLocaleString("en-US");
const plural = (number, thing) => `${count(number)} ${thing}${number === 1 ? "" : "s"}`;
const when = (ms) => new Date(ms).toLocaleString(undefined, { dateStyle: "medium", timeStyle: "short" });
const dayName = (day) => new Date(day * DAY).toLocaleDateString(undefined, { month: "short", day: "numeric", timeZone: "UTC" });
// Spreadsheets would run a text that begins like a formula.
function saveCsv(name, rows) {
  const cell = (value) => (typeof value === "number" ? value : `"${String(value).replace(/^([=+\-@\t\r])/, "'$1").replaceAll('"', '""')}"`);
  const link = el("a", { href: URL.createObjectURL(new Blob([rows.map((row) => row.map(cell).join(",") + "\n").join("")], { type: "text/csv" })), download: name });
  link.click();
  URL.revokeObjectURL(link.href);
}
const button = (text, onclick, className = "") => el("button", { type: "button", textContent: text, onclick, className });
const text = (tag, value, className = "") => el(tag, { textContent: value, className });

let saying = 0;
function say(message) {
  $("#said").textContent = message;
  clearTimeout(saying);
  saying = setTimeout(() => { $("#said").textContent = ""; }, 4000);
}
function problem(message) {
  $("#problem").textContent = message || "";
  $("#problem").hidden = !message;
}

async function api(route, method = "GET", body = undefined) {
  const headers = { "x-relayorb-request": "1" };
  if (adminKey) headers.authorization = "Bearer " + adminKey;
  let response;
  try {
    response = await fetch("/admin/api/" + route, { method, headers, body: body === undefined ? undefined : JSON.stringify(body) });
  } catch {
    throw new Error("The gateway doesn't answer. Check that it's running.");
  }
  const answer = await response.json().catch(() => ({}));
  if (response.status === 401 && me) {
    signedOut("You were signed out. Sign in again.");
  }
  if (!response.ok) throw new Error(answer.error?.message || `The gateway answered with status ${response.status}.`);
  return answer;
}

// Columns are [heading, kind]. Cells hold text, nodes, or lists of both.
const listViews = {}; // What was searched for in each long list, and its page.
/** A table with a search field and pages. `read` gives the words that a row is found by. */
function searchable(name, columns, items, read, row, empty) {
  const size = 50;
  if (items.length <= 10) return table(columns, items.map(row), empty);
  const view = listViews[name] ??= { words: "", page: 0 };
  const box = el("div");
  const draw = () => {
    const words = view.words.toLowerCase().split(/\s+/).filter(Boolean);
    const found = items.filter((item) => { const own = read(item).join(" ").toLowerCase(); return words.every((word) => own.includes(word)); });
    view.page = Math.min(view.page, Math.max(0, Math.ceil(found.length / size) - 1));
    const first = view.page * size, turn = (by) => () => { view.page += by; draw(); };
    box.replaceChildren(table(columns, found.slice(first, first + size).map(row), "Nothing fits. Try other words."),
      el("div", { className: "actions" }, small(found.length > size ? `${count(first + 1)} to ${count(Math.min(first + size, found.length))} of ${count(found.length)}` : found.length < items.length ? `${count(found.length)} of ${count(items.length)}` : ""),
        view.page ? button("Previous", turn(-1)) : null, first + size < found.length ? button("Next", turn(1)) : null));
  };
  draw();
  return [field("Search", `search-${name}`, { type: "search", value: view.words, autocomplete: "off", oninput: (event) => { view.words = event.target.value; view.page = 0; draw(); } }), box];
}
function table(columns, rows, empty) {
  if (!rows.length) return text("p", empty, "nothing");
  return el("div", { className: "table" }, el("table", {},
    el("thead", {}, el("tr", {}, columns.map(([name, kind]) => name
      ? el("th", { className: kind === "num" ? "num" : "", textContent: name, scope: "col" })
      : el("th", {}, text("span", "Actions", "visually-hidden"))))),
    el("tbody", {}, rows.map((cells) => el("tr", {}, cells.map((cell, index) => {
      const [name, kind] = columns[index];
      const className = index === 0 ? "first" : name ? kind || "" : "act";
      const value = el("div", {}, cell);
      const none = !value.hasChildNodes() || value.textContent === "–";
      return el("td", { className: none ? className + " none" : className, "data-label": name || undefined }, value);
    }))))));
}

const PERIODS = [
  ["daily_budget_micros", "spent_today_micros", "today", "each day"],
  ["weekly_budget_micros", "spent_this_week_micros", "this week", "each week"],
  ["monthly_budget_micros", "spent_this_month_micros", "this month", "each month"],
  ["budget_micros", "spent_micros", "in total", "in total"],
];
const limitsOf = (thing) => thing.limits || thing;
function budgets(thing) {
  const limits = limitsOf(thing);
  return PERIODS.filter(([budget]) => limits[budget]).map(([budget, spent, now, each]) => {
    const [most, used, held] = [limits[budget], thing[spent] || 0, thing.held_micros || 0];
    return { most, used, held, now, each, share: (used + held) / most };
  });
}
const tightest = (thing) => budgets(thing).sort((a, b) => b.share - a.share)[0];

function gauge(budget, big = false) {
  const width = (part) => Math.max(0, Math.min(100, (part / budget.most) * 100)) + "%";
  const spent = el("i"), held = el("i", { className: "held" });
  spent.style.width = width(budget.used);
  held.style.width = width(Math.min(budget.held, budget.most - budget.used));
  const holding = budget.held ? `, ${usd(budget.held)} held` : "";
  const full = budget.share >= 0.95;
  const percent = budget.share > 0 && budget.share < 0.01 ? "<1%" : Math.round(budget.share * 100) + "%";
  return el("div", { className: `gauge${big ? " big" : ""}${full ? " full" : ""}` },
    el("div", { className: "bar", role: "img", "aria-label": `${percent} used` }, spent, held),
    el("div", { className: "says" },
      el("span", {}, text("b", usd(budget.used)), ` of ${usd(budget.most)} ${budget.now}${holding}`),
      text("span", percent, full ? "bad" : "")));
}
function gauges(thing, none = "No budget of its own") {
  const all = budgets(thing);
  if (!all.length) return el("div", {}, none, el("small", { textContent: `${usd(thing.spent_micros || 0)} spent` }));
  return all.map((budget) => gauge(budget));
}
const gaugeKey = () => el("div", { className: "key" },
  el("span", {}, el("i"), "Spent"), el("span", {}, el("i", { className: "held" }), "Held for running requests until their real cost is known"));
function rates(thing) {
  const limits = limitsOf(thing);
  return [
    limits.requests_per_minute && `${count(limits.requests_per_minute)} requests a minute`,
    limits.tokens_per_minute && `${count(limits.tokens_per_minute)} tokens a minute`,
    limits.parallel_requests && `${count(limits.parallel_requests)} at once`,
    limits.tool_calls_per_minute && `${count(limits.tool_calls_per_minute)} tool calls a minute`,
  ].filter(Boolean);
}
const small = (value) => el("small", { textContent: value });

// ---------------------------------------------------------------- dialogs and forms

function dialog(title, ...content) {
  const node = el("dialog", { "aria-label": title }, el("div", {}, text("h2", title), content));
  node.addEventListener("close", () => { node.remove(); show(); });
  document.body.append(node);
  node.showModal();
  return node;
}
// Runs `save` with the form's fields. The dialog stays open, with the reason, if it fails.
function form(title, fields, label, save, danger = false) {
  const wrong = el("p", { className: "problem", role: "alert", hidden: true });
  const submit = el("button", { className: danger ? "danger" : "primary", textContent: label });
  const node = el("form", { "aria-label": title }, text("h2", title), fields, wrong,
    el("div", { className: "end" }, button("Cancel", () => box.close()), submit));
  const box = el("dialog", { "aria-label": title }, node);
  box.addEventListener("close", () => { box.remove(); show(); });
  node.addEventListener("submit", async (event) => {
    event.preventDefault();
    submit.disabled = true;
    try {
      const after = await save(node.elements);
      box.close();
      if (after) after();
    } catch (error) {
      wrong.textContent = error.message;
      wrong.hidden = false;
      wrong.scrollIntoView({ block: "nearest" });
    }
    submit.disabled = false;
  });
  document.body.append(box);
  box.showModal();
  return node;
}
function confirm(title, explanation, label, act) {
  form(title, [text("p", explanation)], label, act, true);
}
// How the keys of some providers begin, the longest first.
const KEY_STARTS = [["sk-ant-", "anthropic"], ["sk-or-", "openrouter"], ["gsk_", "groq"], ["AIza", "gemini"], ["xai-", "xai"], ["sk-proj-", "openai"]];
const FIRST_PROVIDERS = ["anthropic", "openai", "gemini"];
/** The fields to connect a provider, and what saves them. */
async function connectFields() {
  const all = (await api("providers")).filter((one) => one.connects);
  const rank = (one) => (FIRST_PROVIDERS.indexOf(one.name) + 1) || 9;
  all.sort((a, b) => rank(a) - rank(b) || a.title.localeCompare(b.title));
  const provider = field("Provider", "provider", { options: all.map((one) => [one.name, one.title]), value: all[0].name });
  const key = field("API key", "key", { type: "password", autocomplete: "new-password", spellcheck: false }, " ");
  const select = $("select", provider), input = $("input", key);
  const follow = () => {
    const ready = all.find((one) => one.name === select.value).ready;
    input.required = !ready;
    $(".hint", key).textContent = ready ? "RelayOrb has a key already. Leave empty to use it." : "Saved encrypted on this gateway, and never shown again.";
  };
  select.addEventListener("change", follow);
  input.addEventListener("input", () => {
    const known = KEY_STARTS.find(([start]) => input.value.trim().startsWith(start));
    if (known && all.some((one) => one.name === known[1])) { select.value = known[1]; follow(); }
  });
  follow();
  const save = async () => {
    const title = all.find((one) => one.name === select.value).title;
    const { models } = await api(`providers/${path(select.value)}/connect`, "POST", { key: input.value.trim() || null });
    input.value = "";
    say(`Connected ${title}, with ${plural(models, "model")}`);
  };
  return { fields: el("div", { className: "fields" }, provider, key), save };
}
async function connectForm() {
  const { fields, save } = await connectFields();
  form("Connect a provider", [text("p", "Adds the provider's models. Azure, Bedrock, Vertex and your own servers need more settings: use Add model for those.", "hint"), fields], "Connect", save);
}
/** What a gateway without models shows first. */
async function connectPanel() {
  const { fields, save } = await connectFields();
  const wrong = el("p", { className: "problem", role: "alert", hidden: true });
  const submit = el("button", { className: "primary", textContent: "Connect" });
  const node = el("form", { className: "panel", "aria-label": "Connect a provider" }, text("h2", "Connect a provider to start"),
    text("p", "Paste an API key from a provider you use. Its models work at once, and the provider bills you as usual."), fields, wrong,
    el("div", { className: "actions" }, submit, button("Add a model on your own server or cloud", () => routeForm(null), "plain")));
  node.addEventListener("submit", async (event) => {
    event.preventDefault();
    submit.disabled = true;
    submit.textContent = "Checking the key…";
    try {
      await save();
      justConnected = true;
      await show();
    } catch (error) {
      wrong.textContent = error.message;
      wrong.hidden = false;
    }
    submit.disabled = false;
    submit.textContent = "Connect";
  });
  return node;
}
let justConnected = false;
const nextSteps = () => el("section", { className: "panel" }, text("h2", "Use it"),
  text("p", "Run Claude Code or Codex through RelayOrb, with a budget of their own:"),
  copyable("Claude Code", "relayorb claude --daily-usd 10"), copyable("Codex", "relayorb codex --daily-usd 10"),
  text("p", "For your own app, make a key. It comes with the address and an example."),
  el("div", { className: "actions" }, button("New key", () => keyForm(null), "primary"), button("Try a model", () => { location.hash = "#/playground"; })));
let hints = 0;
function field(label, name, props = {}, hint = "") {
  const control = el(props.options ? "select" : props.rows ? "textarea" : "input", { name, ...props, options: undefined });
  if (props.options) {
    control.append(...props.options.map(([value, shown]) => el("option", { value, textContent: shown })));
    control.value = props.value ?? "";
  }
  // Without this, screen readers add the hint, and every choice in a list, to the name.
  control.setAttribute("aria-label", label);
  if (!hint) return el("label", { className: "field" }, label, control);
  const id = `hint-${++hints}`;
  control.setAttribute("aria-describedby", id);
  return el("label", { className: "field" }, label, control, el("span", { id, className: "hint", textContent: hint }));
}
const dollars = (micros) => (micros ? micros / 1e6 : "");
const micros = (input) => (Number(input.value) > 0 ? Math.round(Number(input.value) * 1e6) : null);
const whole = (input) => (Number(input.value) > 0 ? Number(input.value) : null);

function limitFields(now = {}, hint = "") {
  const money = { type: "number", min: 0, step: "any", inputMode: "decimal", placeholder: "No limit" };
  const number = { type: "number", min: 1, step: 1, inputMode: "numeric", placeholder: "No limit" };
  return [
    el("fieldset", {}, text("legend", "Budgets in dollars"), hint ? text("p", hint, "hint") : null, el("div", { className: "fields" },
      field("Each day", "daily", { ...money, value: dollars(now.daily_budget_micros) }),
      field("Each week", "weekly", { ...money, value: dollars(now.weekly_budget_micros) }),
      field("Each month", "monthly", { ...money, value: dollars(now.monthly_budget_micros) }),
      field("In total", "total", { ...money, value: dollars(now.budget_micros) }))),
    el("fieldset", {}, text("legend", "Speed limits"), el("div", { className: "fields" },
      field("Requests a minute", "rpm", { ...number, value: now.requests_per_minute ?? "" }),
      field("Tokens a minute", "tpm", { ...number, value: now.tokens_per_minute ?? "" }),
      field("Requests at once", "parallel", { ...number, value: now.parallel_requests ?? "" }),
      field("Tool calls a minute", "tools_rpm", { ...number, value: now.tool_calls_per_minute ?? "" }))),
  ];
}
const readLimits = (fields) => ({
  daily_budget_micros: micros(fields.daily), weekly_budget_micros: micros(fields.weekly),
  monthly_budget_micros: micros(fields.monthly), budget_micros: micros(fields.total),
  requests_per_minute: whole(fields.rpm), tokens_per_minute: whole(fields.tpm), parallel_requests: whole(fields.parallel),
  tool_calls_per_minute: whole(fields.tools_rpm),
});

const words = (input) => input.value.split(/[\s,]+/).filter(Boolean);
const tagField = (now, hint) => field("Tags", "tags", { value: (now || []).join(", "), autocomplete: "off" }, hint);
const headerLines = (headers) => Object.entries(headers || {}).map(([name, value]) => `${name}: ${value}`).join("\n");
const readHeaders = (input) => Object.fromEntries(input.value.split("\n").filter((line) => line.trim()).map((line) => {
  const at = line.indexOf(":");
  if (at < 1) throw new Error("Write each header as Name: value.");
  return [line.slice(0, at).trim(), line.slice(at + 1).trim()];
}));
const check = (label, name, checked) => el("label", { className: "check" }, el("input", { type: "checkbox", name, checked: Boolean(checked) }), label);
// Limits for several things that have names, one on each line. `add` offers names to choose from.
const SHORT = [["rpm", "requests a minute", "requests_per_minute"], ["tpm", "tokens a minute", "tokens_per_minute"], ["parallel", "at once", "parallel_requests"],
  ["daily", "each day", "daily_budget_micros"], ["weekly", "each week", "weekly_budget_micros"], ["monthly", "each month", "monthly_budget_micros"], ["total", "in total", "budget_micros"]];
const says = (limits = {}) => SHORT.filter(([,, name]) => limits[name])
  .map(([, unit, name]) => `${name.endsWith("micros") ? usd(limits[name]) : count(limits[name])} ${unit}`).join(", ");
function limitRow(id, name, limits = {}) {
  const input = (label, key, money) => field(label, `${id}_${key}`, { type: "number", min: money ? 0 : 1, step: money ? "any" : 1, placeholder: "No limit",
    value: money ? dollars(limits[key]) : limits[key] ?? "", "data-limit": key });
  const row = el("fieldset", { className: "limited" }, name ? text("legend", name) : null, el("div", { className: "fields" },
    input("Dollars a day", "daily_budget_micros", true), input("Dollars a month", "monthly_budget_micros", true),
    input("Requests a minute", "requests_per_minute"), input("Tokens a minute", "tokens_per_minute")));
  row.read = () => {
    const now = { ...limits };
    for (const input of row.querySelectorAll("[data-limit]")) now[input.dataset.limit] = input.dataset.limit.endsWith("micros") ? micros(input) : whole(input);
    return now;
  };
  row.dataset.name = name || "";
  return row;
}
function limitRows(title, id, all = {}, names = [], hint = "", label = "Model") {
  const known = el("datalist", { id: `${id}-names` }, names.map((value) => el("option", { value })));
  const rows = el("div", { "data-rows": id });
  const add = (name, limits) => {
    if ([...rows.children].some((row) => row.dataset.name === name)) return;
    const row = limitRow(id, name, limits);
    const remove = button("Remove", () => row.remove(), "plain");
    remove.setAttribute("aria-label", `Remove the limits of ${name}`);
    row.append(remove);
    rows.append(row);
  };
  for (const [name, limits] of Object.entries(all)) add(name, limits);
  const entry = field(label, `${id}_add`, { autocomplete: "off" });
  const input = $("input", entry);
  input.setAttribute("list", known.id);
  const take = () => { if (input.value.trim()) { add(input.value.trim(), {}); input.value = ""; } };
  input.addEventListener("keydown", (event) => { if (event.key === "Enter") { event.preventDefault(); take(); } });
  return el("details", { open: Object.keys(all).length > 0 }, text("summary", title), hint ? text("p", hint, "hint") : null, rows, known,
    el("div", { className: "add" }, entry, button("Add", take)));
}
// The lines that have a limit. Lines without any are the same as none.
function readRows(id) {
  const rows = [...document.querySelectorAll(`dialog [data-rows=${id}] > fieldset`)];
  return Object.fromEntries(rows.map((row) => [row.dataset.name, row.read()]).filter(([, limits]) => Object.values(limits).some(Boolean)));
}
const narrower = (all, whose = "") => Object.entries(all || {}).map(([name, limits]) => el("small", { textContent: `${whose}${name}: ${says(limits)}` }));
const accessLists = () => Object.keys(data.model_groups || {});
const limitable = () => [...accessLists(), ...modelNames()];
const modelRows = (all) => limitRows("Limits on single models", "per_model", all, limitable(), "On top of the limits above, for a model, a group or an access list.");
// Money on top of the budgets, which goes away by itself.
function raiseFields(raise) {
  const now = raise && raise.until_ms > data.now_ms ? raise : null;
  return el("div", { className: "fields" },
    field("Extra dollars for a while", "extra", { type: "number", min: 0, step: "any", placeholder: "None", value: dollars(now?.add_micros) }, now ? `Until ${when(now.until_ms)}` : "Raises each budget, and ends by itself"),
    field("For, in hours", "extra_hours", { type: "number", min: 1, max: 8760, step: 1, value: now ? "" : 24, placeholder: now ? "As it is" : "24" }));
}
function readRaise(fields, before) {
  const add_micros = micros(fields.extra), hours = whole(fields.extra_hours);
  if (!add_micros) return null;
  const lasting = before?.until_ms > data.now_ms;
  // What was there already goes with the last budget. The server says so about anything new.
  if (lasting && !hours && add_micros === before.add_micros && ![fields.daily, fields.weekly, fields.monthly, fields.total].some((input) => micros(input))) return null;
  if (!hours && lasting) return { ...before, add_micros };
  return { add_micros, until_ms: Date.now() + (hours || 24) * 3600000 };
}
function resetFor(kind, name, title = name) {
  return button("Set spending back to zero", () => confirm(`Set the spending of ${title} back to zero?`, "Its budgets start again from zero. The usage and the requests stay in the records.", "Set back",
    async () => { await api("reset", "POST", { kind, name }); say(`${title} starts again from zero`); }));
}
// Tags can have spaces in them.
const commas = (input) => input.value.split(",").map((word) => word.trim()).filter(Boolean);

const modelNames = () => [...Object.keys(data.pools), ...data.routes.map((route) => route.name)];
function modelFields(allowed, everything) {
  const all = !allowed || !allowed.length || allowed.includes("*");
  const names = [...accessLists(), ...modelNames()];
  const kept = (allowed || []).filter((name) => name !== "*" && !names.includes(name));
  const list = el("div", { className: "checks", hidden: all }, [...names, ...kept].map((name) => {
    const pool = data.pools[name];
    const box = el("input", { type: "checkbox", name: "model", value: name, checked: !all && allowed.includes(name) });
    return el("label", {}, box, name, pool ? text("span", "group", "hint") : accessLists().includes(name) ? text("span", "access list", "hint") : null);
  }));
  const choice = (value, label, checked) => el("label", {},
    el("input", { type: "radio", name: "models", value, checked, onchange: () => { list.hidden = value === "all"; } }), label);
  return el("fieldset", {}, text("legend", "Models"),
    el("div", { className: "checks" }, choice("all", everything, all), choice("some", "Only these", !all)), list);
}
function readModels(fields, everything) {
  if (fields.models.value === "all") return everything;
  const chosen = [...document.querySelectorAll("dialog [name=model]:checked")].map((box) => box.value);
  if (!chosen.length) throw new Error("Choose at least one model.");
  return chosen;
}

// Which MCP servers and tools a key, team or user may use. `null` leaves it to the others.
function toolFields(allowed, servers, inherit) {
  if (!servers.length && !allowed) return null;
  const now = !allowed ? "inherit" : !allowed.length ? "none" : allowed.includes("*") ? "all" : "some";
  const own = new Map(servers.map(({ name }) => [name, []]));
  const other = [];
  for (const grant of now === "some" ? allowed : []) {
    const [server, ...tool] = grant.split("/");
    if (own.has(server)) own.get(server).push(tool.length ? tool.join("/") : "*"); else other.push(grant);
  }
  const list = el("div", { className: "tools", hidden: now !== "some" }, [...own].map(([name, tools]) => {
    const which = field(`Tools of ${name}`, "mcp_tools", { value: tools.includes("*") ? "" : tools.join(", "), placeholder: "All its tools", autocomplete: "off", disabled: !tools.length, "data-server": name });
    const box = el("input", { type: "checkbox", name: "mcp_server", value: name, checked: tools.length > 0, onchange: () => { $("input", which).disabled = !box.checked; } });
    return el("div", { className: "row" }, el("label", {}, box, name), which, toolPicker(name, $("input", which), box));
  }), other.map((grant) => el("div", { className: "row" }, el("label", {}, el("input", { type: "checkbox", name: "mcp_other", value: grant, checked: true }), grant))),
  text("p", "Separate names with commas. A * stands for any text, as in get_*.", "hint"));
  const choice = (value, label) => el("label", {},
    el("input", { type: "radio", name: "mcp", value, checked: now === value, onchange: () => { list.hidden = value !== "some"; } }), label);
  return el("fieldset", {}, text("legend", "MCP tools"), el("div", { className: "checks" },
    choice("inherit", inherit), choice("all", "All servers, also new ones"), choice("some", "Only these"), choice("none", "None at all")), list);
}
// The tools that a server has now, to tick instead of typing their names.
function toolPicker(server, input, box) {
  const wanted = () => input.value.split(/[\s,]+/).filter(Boolean);
  const fits = (name) => box.checked && (!input.value.trim() || wanted().some((one) => new RegExp(`^${one.split("*").map((part) => part.replace(/[^\w]/g, "\\$&")).join(".*")}$`).test(name)));
  const place = el("div", {}, text("p", "Asking the server…", "hint"));
  const show = (tools) => {
    const boxes = tools.map((tool) => el("input", { type: "checkbox", checked: fits(tool.name), onchange: () => write() }));
    // Without names, the server's later tools are included too.
    function write(whole = false) {
      const chosen = tools.filter((_, index) => boxes[index].checked).map((tool) => tool.name);
      box.checked = chosen.length > 0;
      input.disabled = !box.checked;
      input.value = whole ? "" : chosen.join(", ");
    }
    const tick = (which, whole) => () => { boxes.forEach((one, index) => { one.checked = which(tools[index]); }); write(whole); };
    const reads = (tool) => Boolean(tool.annotations?.readOnlyHint);
    // The ticks always show what would be saved.
    const redraw = () => boxes.forEach((one, index) => { one.checked = fits(tools[index].name); });
    box.addEventListener("change", redraw);
    input.addEventListener("input", redraw);
    place.replaceChildren(el("div", { className: "checks" }, tools.map((tool, index) => el("label", { title: tool.description || "" }, boxes[index], tool.name, reads(tool) ? text("span", "only reads", "hint") : null))),
      el("div", { className: "actions" }, button("Tick all", tick(() => true, true)), tools.some(reads) ? button("Tick only those that read", tick(reads)) : null),
      tools.some(reads) ? text("p", "Each server says itself which tools only read.", "hint") : null);
  };
  let asked = false;
  return el("details", { ontoggle: async (event) => {
    if (!event.target.open || asked) return;
    asked = true;
    const state = await api(`mcp/${path(server)}`).catch((error) => ({ tools: [], reason: error.message }));
    const tools = state.tools.filter((tool) => tool.offered);
    if (tools.length) show(tools); else place.replaceChildren(text("p", state.reason || "It offers no tools.", "hint"));
  } }, text("summary", "Choose from its tools"), place);
}
function readTools(fields, before) {
  if (!fields.mcp) return before ?? null;
  if (fields.mcp.value === "inherit") return null;
  if (fields.mcp.value === "none") return [];
  if (fields.mcp.value === "all") return ["*"];
  const chosen = [...document.querySelectorAll("dialog [name=mcp_tools]:enabled")].flatMap((input) => {
    const tools = input.value.split(/[\s,]+/).filter(Boolean), server = input.dataset.server;
    return tools.length ? tools.map((tool) => `${server}/${tool}`) : [server];
  });
  chosen.push(...[...document.querySelectorAll("dialog [name=mcp_other]:checked")].map((box) => box.value));
  if (!chosen.length) throw new Error("Choose at least one MCP server, or none at all.");
  return chosen;
}
// Guardrails that only run for those who name them. The others run for everyone anyway.
function railFields(chosen, all, hint) {
  const now = chosen || [];
  const names = [...new Set([...all.filter((rail) => rail.optional).map((rail) => rail.name), ...now])];
  if (!names.length) return null;
  const about = Object.fromEntries(all.map((rail) => [rail.name, rail.description]));
  return el("fieldset", {}, text("legend", "Guardrails"), text("p", hint, "hint"), el("div", { className: "checks" }, names.map((name) =>
    el("label", {}, el("input", { type: "checkbox", name: "guardrail", value: name, checked: now.includes(name) }), name, about[name] ? text("span", about[name], "hint") : null))));
}
const readRails = () => [...document.querySelectorAll("dialog [name=guardrail]:checked")].map((box) => box.value);
const allRails = async () => (await api("guardrails")).guardrails;
const mcpServers = async () => (await api("mcp")).servers;

// Every model by name, with those that a pattern stands for.
const singleModels = () => [...new Set(data.routes.flatMap((route) => route.models || [route.name]))].sort();
// A list of models to choose from, which can be hundreds. `weight` adds a number to each.
function picker(title, name, chosen, options, hint, weight = false) {
  const known = el("datalist", { id: `${name}-models` }, options.map((value) => el("option", { value })));
  const rows = el("div", { className: "picked" });
  const add = (model, share = 1) => {
    if ([...rows.children].some((row) => row.dataset.model === model)) return;
    const row = el("div", { className: "row", "data-model": model }, weight
      ? field(model, name, { type: "number", min: 1, step: 1, required: true, value: share, "data-model": model })
      : el("span", {}, el("input", { type: "hidden", name, value: 1, "data-model": model }), model),
    button("Remove", () => { row.remove(); $("input", entry).focus(); }, "plain"));
    row.querySelector("button").setAttribute("aria-label", `Remove ${model}`);
    rows.append(row);
  };
  const entry = field("Add a model", `${name}_add`, { autocomplete: "off" });
  const input = $("input", entry);
  input.setAttribute("list", known.id);
  const take = () => {
    const model = input.value.trim();
    if (!model) return;
    input.setCustomValidity(options.includes(model) ? "" : "There is no model with this name.");
    if (input.reportValidity()) { add(model); input.value = ""; }
  };
  input.addEventListener("input", () => input.setCustomValidity(""));
  input.addEventListener("keydown", (event) => { if (event.key === "Enter") { event.preventDefault(); take(); } });
  for (const [model, share] of chosen) add(model, share);
  return el("fieldset", {}, text("legend", title), hint ? text("p", hint, "hint") : null, rows, known,
    el("div", { className: "add" }, entry, button("Add", take)));
}
const picked = (name) => [...document.querySelectorAll(`dialog [name=${name}]`)].map((input) => [input.dataset.model, Number(input.value)]);

function copyable(title, value) {
  const copy = button("Copy", async () => {
    try {
      await navigator.clipboard.writeText(value);
      copy.textContent = "Copied";
    } catch {
      getSelection().selectAllChildren(shown);
      copy.textContent = "Press Ctrl+C";
    }
  }, "plain");
  const shown = text("pre", value);
  return el("div", { className: "copy" }, el("div", { className: "head" }, text("h3", title), copy), shown);
}

// ---------------------------------------------------------------- charts

// The biggest five get a color, and the rest share one.
function series(rows) {
  const totals = new Map();
  for (const row of rows) totals.set(row.name, (totals.get(row.name) || 0) + row.spent_micros);
  const names = [...totals].sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0])).map(([name]) => name);
  const shown = names.length > 6 ? names.slice(0, 5) : names.slice(0, 6);
  return { shown, others: names.length > shown.length, color: (name) => {
    const index = shown.indexOf(name);
    return index < 0 || index > 4 ? "var(--s0)" : `var(--s${index + 1})`;
  } };
}
const nameless = (name) => name || "None";

function chart(rows, days) {
  const today = Math.floor(data.now_ms / DAY);
  const slots = Array.from({ length: days }, (_, index) => ({ day: today - days + 1 + index, total: 0, parts: new Map() }));
  const { shown, others, color } = series(rows);
  for (const row of rows) {
    const slot = slots[row.day - today + days - 1];
    if (!slot || !row.spent_micros) continue;
    const name = shown.includes(row.name) ? row.name : "Everything else";
    slot.total += row.spent_micros;
    slot.parts.set(name, (slot.parts.get(name) || 0) + row.spent_micros);
  }
  const most = Math.max(...slots.map((slot) => slot.total));
  if (!most) return text("p", "Nothing spent in this time.", "nothing");
  const order = [...shown, ...(others ? ["Everything else"] : [])];
  const holder = el("div", { className: "chart" });
  const tip = el("div", { className: "tip", hidden: true });
  const draw = () => {
    const width = Math.max(holder.clientWidth, 280), height = 230, bottom = 26, top = 12;
    const power = 10 ** Math.floor(Math.log10(most));
    const limit = [1, 1.2, 1.6, 2, 3, 4, 5, 6, 8, 10].map((step) => step * power).find((step) => step >= most);
    const left = 14 + usd(limit).length * 7;
    const y = (value) => top + (height - top - bottom) * (1 - value / limit);
    const slotWidth = (width - left) / days, barWidth = Math.max(1, Math.min(26, slotWidth - 2));
    const root = svg("svg", { viewBox: `0 0 ${width} ${height}`, role: "group", "aria-label": "Spending per day (UTC)" });
    for (const value of [0, limit / 2, limit]) {
      const label = svg("text", { x: left - 8, y: y(value) + 4, "text-anchor": "end" });
      label.textContent = usd(value);
      root.append(svg("line", { x1: left, x2: width, y1: y(value), y2: y(value) }), label);
    }
    const every = Math.ceil(days / Math.max(2, Math.floor((width - left) / 80)));
    slots.forEach((slot, index) => {
      const x = left + index * slotWidth, from = x + (slotWidth - barWidth) / 2;
      const parts = order.filter((name) => slot.parts.has(name));
      const group = svg("g", { role: "img", "aria-label": `${dayName(slot.day)}: ${usd(slot.total)}`, ...(slot.total ? { tabindex: 0 } : {}) },
        svg("rect", { class: "hit", x, y: top, width: slotWidth, height: height - top - bottom }));
      let base = y(0);
      parts.forEach((name, position) => {
        const tall = y(0) - y(slot.parts.get(name)), last = position === parts.length - 1;
        const height = Math.max(0.5, tall - (last ? 0 : Math.min(2, tall / 2)));
        const corner = last ? Math.min(4, height, barWidth / 2) : 0, peak = base - height, to = from + barWidth;
        const bar = svg("path", { d: `M${from} ${base}V${peak + corner}Q${from} ${peak} ${from + corner} ${peak}H${to - corner}Q${to} ${peak} ${to} ${peak + corner}V${base}Z` });
        bar.style.fill = color(name);
        group.append(bar);
        base -= tall;
      });
      if ((days - 1 - index) % every === 0) {
        const last = index === days - 1;
        const label = svg("text", { x: last ? width : x + slotWidth / 2, y: height - 7, "text-anchor": last ? "end" : "middle" });
        label.textContent = dayName(slot.day);
        root.append(label);
      }
      const point = () => {
        tip.replaceChildren(text("strong", `${dayName(slot.day)}: ${usd(slot.total)}`),
          ...parts.map((name) => el("div", {}, text("span", nameless(name)), text("span", usd(slot.parts.get(name))))));
        tip.hidden = false;
        tip.style.left = Math.max(0, Math.min(x + slotWidth / 2 - tip.offsetWidth / 2, width - tip.offsetWidth)) + "px";
        tip.style.top = Math.max(0, y(slot.total) - tip.offsetHeight - 10) + "px";
      };
      if (slot.total) {
        for (const event of ["pointerenter", "focus"]) group.addEventListener(event, point);
        for (const event of ["pointerleave", "blur"]) group.addEventListener(event, () => { tip.hidden = true; });
      }
      root.append(group);
    });
    holder.replaceChildren(root, tip);
  };
  new ResizeObserver(draw).observe(holder);
  const legend = order.length > 1 && el("div", { className: "key" }, order.map((name) => {
    const mark = el("i");
    mark.style.setProperty("--c", color(name));
    return el("span", {}, mark, nameless(name));
  }));
  return el("div", { className: "chart-block" }, holder, legend || null);
}

// ---------------------------------------------------------------- pages

const OUTCOMES = {
  tool_error: ["Tool reported a problem", "warn", "The tool ran and said that it couldn't do what it was asked. The model gets to read why."],
  guardrail_blocked: ["Blocked", "warn", "A guardrail stopped it. Nothing that it objected to went further."],
  guardrail_unavailable: ["Not checked", "bad", "A guardrail couldn't check it, so it wasn't sent. It cost nothing."],
  unknown_guardrail: ["Unknown guardrail", "warn", "The request named a guardrail that doesn't exist. It cost nothing."],
  tool_refused: ["Refused by the server", "bad", "The MCP server didn't take the call. It cost nothing."],
  tool_denied: ["Refused, tool not allowed", "bad", "The key can't use this tool, or there is no such tool. Nothing was sent."],
  input_required: ["Waiting for an answer", "", "The server or agent asked the user something first. The next message goes on from there."],
  sign_in_required: ["Not signed in", "warn", "Nobody has signed in to this MCP server or agent for the key yet. The client got a link."],
  unreachable: ["Server unreachable", "bad", "No connection to the MCP server or agent. It cost nothing."],
  task_failed: ["Agent's task failed", "warn", "The agent said that it couldn't finish. Its answer says why."],
  task_canceled: ["Agent's task canceled", "", "Someone canceled the agent's task."],
  task_rejected: ["Agent said no", "warn", "The agent didn't take the task."],
  task_open: ["Agent still at work", "", "The agent goes on with its task. The most it can cost is held until it says that it's done."],
  agent_refused: ["Refused by the agent", "bad", "The agent didn't take the message. It cost nothing."],
  agent_blocked: ["Refused, agent blocked", "bad", "An admin blocked this agent. Nothing was sent."],
  no_answer: ["No answer", "bad", "The agent ended the connection without an answer. It cost nothing."],
  chain_limit: ["Refused, chain too long", "bad", "The chain of calls was as deep or had as many calls as it may. This stops loops. Nothing was sent."],
  completed: ["Completed", "good", "The answer is complete, and this is its real cost."],
  cached: ["From cache", "good", "Answered from memory at no cost."],
  pending: ["Running", "", "The most it can cost is held until the provider reports the real cost."],
  interrupted: ["Cut off", "warn", "The answer ended early. The cost is what the provider reported."],
  interrupted_estimate: ["Cut off, cost estimated", "warn", "The request ended before the provider reported its usage, so the cost is a high estimate. Correct it if you know the real cost."],
  completed_estimate: ["Completed, cost estimated", "warn", "The provider reported no usage, so the cost is a high estimate. Correct it if you know the real cost."],
  over_reservation: ["Cost more than held", "bad", "The provider reported more than the most this request should have cost."],
  unresolved: ["Still running", "", "A batch or a video isn't done yet. The most it can cost is held until then, and the real cost replaces it."],
  unused: ["Not needed", "", "This held money for the next answer of a voice conversation, which never came. It cost nothing."],
  reconciled: ["Corrected", "good", "Someone entered the real cost."],
  imported: ["Before the switch", "", "What was spent before the switch to RelayOrb."],
  blocked: ["Refused, customer blocked", "bad", "An admin blocked the customer that this request is for. Nothing was sent."],
  over_budget: ["Refused, over budget", "bad", "The most it could cost didn't fit the budget. Nothing was sent."],
  rate_limited: ["Refused, too fast", "bad", "A speed limit was reached. Nothing was sent."],
  agent_denied: ["Refused, agent not allowed", "bad", "The key can't use this agent. Nothing was sent."],
  route_denied: ["Refused, model not allowed", "bad", "The key can't use this model. Nothing was sent."],
  missing_provider_key: ["Refused, no provider key", "bad", "The provider's key for this model isn't set. Nothing was sent. Enter it on the Models page."],
  unpriced_request: ["Refused, no price", "bad", "The cost couldn't be bounded, so nothing was sent."],
  unsupported_request: ["Refused, not supported", "bad", "The model can't do what the request asked for. The answer to the client says what."],
  invalid_json: ["Refused, not JSON", "bad", "The request's body wasn't valid JSON."],
  missing_model: ["Refused, no model", "bad", "The request didn't name a model."],
  video_failed: ["Video failed", "bad", "The provider couldn't make the video, and it cost nothing."],
  video_failed_estimate: ["Video failed, cost estimated", "bad", "The provider didn't say whether it charges for this video, so the most it could cost is counted. Correct it if you know the real cost."],
  setting_refused: ["Setting refused", "", "The model doesn't take temperature or top_p, so RelayOrb sent the request again without it. This attempt cost nothing."],
  provider_rejected: ["Provider refused", "bad", "The provider refused the request and charged nothing."],
  provider_error: ["Provider failed", "bad", "The provider answered with an error after it had started. The cost is what it reported."],
  unanswered: ["No answer", "bad", "The provider never sent anything back. Nothing was charged."],
  upstream_error: ["Provider unreachable", "bad", "No connection to the provider. Nothing was charged."],
};
// What one can look for in the list of requests, instead of forty results.
const RESULTS = {
  "Completed": ["completed", "completed_estimate", "cached", "reconciled", "imported"],
  "Running": ["pending", "unresolved", "task_open", "input_required"],
  "Refused by a budget or limit": ["over_budget", "rate_limited", "chain_limit"],
  "Refused for lack of access": ["route_denied", "tool_denied", "agent_denied", "blocked", "agent_blocked", "sign_in_required"],
  "Stopped by a guardrail": ["guardrail_blocked"],
  "Failed at the provider, server or agent": ["provider_rejected", "provider_error", "upstream_error", "unanswered", "tool_error", "tool_refused", "unreachable", "agent_refused", "no_answer", "task_failed", "task_rejected", "video_failed", "video_failed_estimate"],
  "Request or settings wrong": ["invalid_json", "missing_model", "unsupported_request", "unpriced_request", "missing_provider_key", "unknown_guardrail", "guardrail_unavailable"],
  "Cut off": ["interrupted", "interrupted_estimate", "task_canceled"],
  "Cost estimated": ["completed_estimate", "interrupted_estimate", "video_failed_estimate", "over_reservation"],
};
const outcome = (name) => {
  const [label, tone] = OUTCOMES[name] || [name.replaceAll("_", " "), ""];
  return text("span", label, tone);
};
const active = (key) => key.source === "config" || (!key.revoked_ms && !(key.expires_ms && key.expires_ms <= data.now_ms));
const top = (title, ...actions) => el("div", { className: "top" }, text("h1", title), el("div", { className: "actions" }, actions));
const admin = () => me.role === "admin";
const seesAll = () => me.role !== "member";
const runs = (organization) => admin() || (me.role === "member" && !!me.organizations?.includes(organization));
const runsAny = () => admin() || (me.role === "member" && !!me.organizations?.length);
const leads = (team) => admin() || me.teams?.[team] === "lead";
const canMakeKeys = () => me.role !== "viewer";

function warnings() {
  const { routes, prices: { routes: priced, list } } = data;
  const names = (wanted) => routes.map((route) => route.name).filter((name) => wanted(priced[name] || {})).join(", ");
  const lacksKey = (price) => /isn't set/.test(price.error || "");
  const keyless = names(lacksKey), unpriced = names((price) => price.error && !lacksKey(price)), stale = names((price) => price.listing?.stale);
  const cooling = routes.filter((route) => route.cooling).map((route) => route.name).join(", ");
  const found = [
    keyless && `These models refuse requests until their provider's key is entered on the Models page: ${keyless}.`,
    unpriced && `These models have no known price, so they refuse requests: ${unpriced}.`,
    ...Object.entries(priced).filter(([, price]) => price.warning).map(([name, price]) => `${name}: ${price.warning}`),
    stale && `These prices were last checked more than two weeks ago: ${stale}.`,
    cooling && `These models failed just now and are tried last for a while: ${cooling}.`,
    list.error && `The last price update failed, so the last good prices are in use: ${list.error}`,
    ...(data.warnings || []),
  ].filter(Boolean);
  return found.length ? el("section", { className: "panel" }, text("h2", "Needs attention"), found.map((line) => text("p", line))) : null;
}

// Budgets that are only about a part of what someone does.
const NARROW = { team_member: ["member's share", "teams"], key_model: ["model of a key", "keys"], user_model: ["model of a user", "users"], team_model: ["model of a team", "teams"],
  organization: ["organization", "organizations"], organization_model: ["model of an organization", "organizations"],
  gateway_model: ["model", "settings"], provider: ["provider", "settings"], customer: ["customer", "customers"], tag: ["tag", "customers"] };
async function overviewPage() {
  const [usage, teams, users, narrow, performance] = await Promise.all([api("usage?days=30&by=model"), api("teams"), api("users"), seesAll() ? api("budgets") : [], api("performance?hours=24")]);
  if (admin() && !data.routes.length && !Object.keys(data.pools).length && !usage.length) {
    const [servers, agents] = await Promise.all([mcpServers(), agentList()]);
    if (!servers.length && !agents.length) return [top("Welcome to RelayOrb"), warnings(), await connectPanel()];
  }
  const today = Math.floor(data.now_ms / DAY);
  const spent = (days) => usage.filter((row) => row.day > today - days).reduce((sum, row) => sum + row.spent_micros, 0);
  const candidates = [
    ...data.apps.filter(active).map((key) => ({ name: key.app, kind: "key", page: "keys", thing: key })),
    ...teams.map(({ team }) => ({ name: team.name, kind: "team", page: "teams", thing: team })),
    ...users.map((user) => ({ name: user.name, kind: "user", page: "users", thing: user })),
  ].map((row) => ({ ...row, budget: tightest(row.thing) })).filter((row) => row.budget)
    .concat(narrow.filter((row) => NARROW[row.scope]).map((row) => {
      const [, , now, each] = PERIODS.find(([name]) => name === (row.period === "lifetime" ? "budget_micros" : `${row.period}_budget_micros`));
      const [kind, page] = NARROW[row.scope], [most, used] = [row.budget_micros, row.spent_micros];
      return { name: row.name, kind, page, budget: { most, used, held: Math.max(0, most - used - row.remaining_micros), now, each, share: (most - row.remaining_micros) / most } };
    }))
    .sort((a, b) => b.budget.share - a.budget.share).slice(0, 6);
  const everything = data.whole && tightest({ limits: data.whole.limits, ...data.whole.totals });
  const first = !data.apps.length && !usage.length && canMakeKeys();
  return [
    top(`${usd(spent(1))} today, ${usd(spent(30))} in 30 days`, canMakeKeys() ? button("New key", () => keyForm(null), "primary") : null),
    warnings(),
    justConnected && !usage.length ? nextSteps() : null,
    first ? el("section", { className: "panel" }, text("h2", "Make your first key"),
      text("p", "Every app or person gets a key with a budget. RelayOrb stops requests before they pass it.")) : null,
    everything ? el("section", { className: "panel" }, text("h2", "The whole gateway"), gauge(everything, true)) : null,
    el("div", { className: "columns" },
      el("section", { className: "panel" }, text("h2", "Closest to their limits"),
        candidates.length ? el("ul", { className: "closest" }, candidates.map((row) => el("li", {},
          el("div", { className: "name" }, el("a", { href: `#/${row.page}`, textContent: row.name }), text("span", row.kind, "muted")), gauge(row.budget))))
          : text("p", "No key, team or user has a budget yet.", "nothing"),
        candidates.length ? gaugeKey() : null),
      el("section", { className: "panel" }, text("h2", "Spending per day by model"), chart(usage, 30))),
    performance.length ? performanceTable(performance) : null,
  ];
}

const usageView = { days: 30, by: "model", split: "" };
async function usagePage() {
  const LABELS = ["customer", "tag", "organization"], isLabel = LABELS.includes(usageView.by);
  const split = usageView.split === usageView.by || (usageView.by === "pool" && usageView.split === "route") || (isLabel && ["model", "provider", "route"].includes(usageView.split)) ? "" : usageView.split;
  const query = `usage?days=${usageView.days}&by=${usageView.by}${split && `&split=${split}`}`;
  const rows = await api(query);
  const totals = new Map();
  for (const row of rows) {
    const key = JSON.stringify([row.name, row.split]);
    const sum = totals.get(key) || { name: row.name, split: row.split, requests: 0, input: 0, output: 0, spent: 0 };
    sum.requests += row.requests; sum.input += row.input_tokens; sum.output += row.output_tokens; sum.spent += row.spent_micros;
    totals.set(key, sum);
  }
  const all = [...totals.values()].sort((a, b) => b.spent - a.spent);
  const pick = (label, name, options) => field(label, name, { options, value: String(usageView[name]), onchange: (event) => {
    usageView[name] = name === "days" ? Number(event.target.value) : event.target.value;
    show();
  } });
  const download = () => {
    saveCsv(`relayorb-usage-by-${usageView.by}${split && `-and-${split}`}.csv`, [["day", "name", ...(split ? ["split"] : []), "requests", "input_tokens", "output_tokens", "spent_usd"],
      ...rows.map((row) => [new Date(row.day * DAY).toISOString().slice(0, 10), row.name, ...(split ? [row.split] : []), row.requests, row.input_tokens, row.output_tokens, row.spent_micros / 1e6])]);
  };
  const names = { model: "Model", pool: "Name in requests", route: "Route", key: "Key", team: "Team", user: "User", ...((seesAll() || me.organizations?.length) && { organization: "Organization" }), customer: "Customer", tag: "Tag", provider: "Provider" };
  return [
    top("Usage",
      pick("Time", "days", [["7", "7 days"], ["30", "30 days"], ["90", "90 days"], ["365", "A year"]]),
      pick("Show by", "by", Object.entries(names)),
      pick("And by", "split", [["", "Nothing else"], ...Object.entries(names).filter(([name]) => ![...LABELS, "pool", usageView.by, ...(usageView.by === "pool" ? ["route"] : []), ...(isLabel ? ["model", "provider", "route"] : [])].includes(name))]), button("Download CSV", download)),
    el("section", { className: "panel" }, usageView.by === "tag" ? text("p", "A request with several tags counts for each of them.", "hint") : null, chart(rows, usageView.days)),
    el("section", { className: "panel" }, table(
      [[names[usageView.by]], ...(split ? [[names[split]]] : []), ["Requests", "num"], ["Tokens in", "num"], ["Tokens out", "num"], ["Spent", "num"]],
      all.map((sum) => [text("span", nameless(sum.name), "name"), ...(split ? [nameless(sum.split)] : []), count(sum.requests), count(sum.input), count(sum.output), usd(sum.spent)]),
      "No requests in this time.")),
  ];
}

const requestView = { offset: 0, id: "", outcome: "", app: "", team: "", kind: "", days: "", customer: "", tag: "", model: "", user: "" };
const allRequests = () => Object.fromEntries(Object.keys(requestView).map((name) => [name, name === "offset" ? 0 : ""]));
async function requestsPage() {
  const size = 50;
  const ask = (more) => {
    const { days, ...view } = requestView;
    const wanted = Object.entries({ ...view, ...more, ...(days && { since_ms: Date.now() - days * 86400000 }) });
    return api("requests?" + new URLSearchParams(wanted.filter(([, value]) => value !== "")));
  };
  const rows = await ask({ limit: size + 1 });
  const teams = [...new Set([...Object.keys(data.teams || {}), ...data.apps.map((key) => key.team)])].filter(Boolean).sort();
  const pick = (label, name, options) => field(label, name, { options, value: requestView[name], onchange: change(name) });
  const download = async () => {
    const columns = { time: (row) => new Date(row.started_ms).toISOString(), took_ms: (row) => row.took_ms, key: (row) => row.app, team: (row) => row.team, user: (row) => row.user, customer: (row) => row.customer, provider: (row) => row.provider, model_or_tool: (row) => row.model,
      result: (row) => row.outcome, input_tokens: (row) => row.usage?.input, cache_read_tokens: (row) => row.usage?.cache_read, cache_write_tokens: (row) => row.usage && row.usage.cache_write + row.usage.cache_write_1h, output_tokens: (row) => row.usage?.output, cost_usd: (row) => row.cost_micros === null ? "" : row.cost_micros / 1e6, id: (row) => row.id };
    const all = [];
    const most = 10000;
    // New requests would move the others while this reads them.
    const until_ms = Date.now();
    while (all.length < most) {
      const more = await ask({ limit: 500, offset: all.length, until_ms });
      all.push(...more);
      if (more.length < 500) break;
    }
    saveCsv("relayorb-requests.csv", [Object.keys(columns), ...all.map((row) => Object.values(columns).map((read) => read(row) ?? ""))]);
    if (all.length >= most) say(`Saved the newest ${count(most)} requests. Choose a shorter time for the others.`);
  };
  const change = (name) => (event) => { requestView[name] = event.target.value; requestView.offset = 0; show(); };
  const go = (by) => () => { requestView.offset = Math.max(0, requestView.offset + by); show(); };
  const only = ["model", "user", "customer", "tag"].filter((name) => requestView[name]);
  return [
    top("Requests",
      only.map((name) => button(`Only ${name === "model" && requestView.kind === "agents" ? "agent" : name} ${requestView[name]} ×`, () => { requestView[name] = ""; requestView.offset = 0; show(); })),
      pick("When", "days", [["", "Any time"], ["1", "Last 24 hours"], ["7", "Last 7 days"], ["30", "Last 30 days"]]),
      pick("What", "kind", [["", "Everything"], ["models", "Models"], ["tools", "Tools"], ["agents", "Agents"]]),
      teams.length ? pick("Team", "team", [["", "All teams"], ...teams.map((name) => [name, name])]) : null,
      pick("Key", "app", [["", "All keys"], ...data.apps.map((key) => [key.app, key.app])]),
      pick("Result", "outcome", [["", "All results"], ...Object.entries(RESULTS).map(([label, names]) => [names.join(), label])]),
      field("Request ID", "id", { value: requestView.id, onchange: change("id"), type: "search", spellcheck: false }),
      rows.length ? button("Download CSV", () => download().catch((error) => say(error.message))) : null),
    el("section", { className: "panel" },
      table([["Time"], ["Key"], ["Model, tool or agent"], ["Result"], ["Tokens in", "num"], ["Tokens out", "num"], ["Cost", "num"], [""]], rows.slice(0, size).map((row) => {
        const usage = row.usage;
        const input = usage ? usage.input + usage.cache_read + usage.cache_write + usage.cache_write_1h : null;
        return [when(row.started_ms), [row.app, row.team || row.user ? small([row.team && `Team ${row.team}`, row.user].filter(Boolean).join(", ")) : null], row.provider === "mcp" ? row.model : row.provider === "a2a" ? [row.model, small("Agent")] : [row.route || "–", row.model && row.model !== row.route ? small(row.model) : null], [outcome(isStopped(row) ? "guardrail_blocked" : row.outcome), row.guardrails && !row.outcome.startsWith("guardrail") ? small(railShort(row.guardrails)) : null],
          [input === null ? "–" : count(input), usage?.cache_read ? small(`${count(usage.cache_read)} cached`) : null], usage ? count(usage.output) : "–",
          row.cost_micros !== null ? usd(row.cost_micros) : row.reserved_micros !== null ? `${usd(row.reserved_micros)} held` : "–",
          button("Details", () => requestDetails(row), "plain")];
      }), Object.values(requestView).some(Boolean) ? "No request matches." : "No requests yet. Make a key and send one."),
      el("div", { className: "actions" },
        requestView.offset ? button("Newer", go(-size)) : null, rows.length > size ? button("Older", go(size)) : null)),
  ];
}
const lasted = (ms) => ms === null ? "–" : ms < 1000 ? `${count(ms)} ms` : `${(ms / 1000).toFixed(1)} s`;
// How often each model failed, and how long it took.
function performanceTable(rows) {
  const failed = RESULTS["Failed at the provider, server or agent"].join();
  return el("section", { className: "panel" }, text("h2", "How models did in the last 24 hours"),
    table([["Model"], ["Requests", "num"], ["Failed", "num"], ["Typical time", "num"], ["Slowest 5% took", "num"]], rows.slice(0, 12).map((row) => {
      const share = row.failed / row.requests;
      return [[row.route, row.model && row.model !== row.route ? small(row.model) : null], count(row.requests),
        row.failed ? button(`${(share * 100).toFixed(share < 0.1 ? 1 : 0)}%`, () => showRequests({ model: row.model, outcome: failed, days: "1" }), share >= 0.05 ? "plain danger" : "plain") : "0%",
        lasted(row.typical_ms), row.slow_ms === null ? "–" : `over ${lasted(row.slow_ms)}`];
    }), ""), text("p", "Times are until the whole answer was there.", "hint"));
}
const showRequests = (only) => { Object.assign(requestView, allRequests(), only); location.hash === "#/requests" ? show() : (location.hash = "#/requests"); };
const took = (row) => (row.took_ms === null ? "–" : row.took_ms < 1000 ? `${row.took_ms} ms` : row.took_ms < 120000 ? `${(row.took_ms / 1000).toFixed(1)} s` : `${Math.round(row.took_ms / 60000)} min`);
const isStopped = (row) => row.guardrails?.some((note) => note.action === "blocked") && !row.outcome.startsWith("guardrail");
const railNote = (note) => `${note.guardrail} ${note.action} ${Object.entries(note.found).map(([kind, times]) => `${count(times)} ${kindName(kind)}`).join(", ")}`;
const railShort = (notes) => {
  const totals = {};
  for (const note of notes) totals[note.action] = (totals[note.action] || 0) + Object.values(note.found).reduce((sum, times) => sum + times, 0);
  return Object.entries(totals).map(([action, times]) => `${count(times)} ${action}`).join(", ");
};
const kindName = (kind) => (/^[a-z_]+$/.test(kind) ? kind.replaceAll("_", " ").replace(/\b(iban|ip|mac|id|url|jwt|api|aws|gcp|ssh)\b/g, (word) => word.toUpperCase()) : kind);
const titled = (value) => value[0].toUpperCase() + value.slice(1);
// One prompt or answer, as a conversation reads.
const WRITERS = { system: "Instructions", developer: "Instructions", user: "User", assistant: "Model", tool: "Tool result" };
const spoken = (message) => {
  const calls = (message.tool_calls || []).map((call) => el("pre", {}, text("b", call.name), ` ${typeof call.arguments === "string" ? call.arguments : JSON.stringify(call.arguments, null, 2)}`));
  return el("li", { className: message.role === "assistant" ? "answer" : "" }, text("h4", WRITERS[message.role] || message.role),
    message.content || !calls.length ? text("p", message.content || "Nothing in writing") : null, calls);
};
async function readText(row, place) {
  try {
    const { keeps, kept, input, output, truncated, expires_ms } = await api(`requests/${path(row.id)}/content`);
    if (!kept) return place.replaceChildren(...(keeps ? [text("p", "The text of this request isn't kept.", "hint")] : []));
    place.replaceChildren(text("h3", "What was said"), el("ol", { className: "talk" }, [...input, ...output].map(spoken)),
      text("p", `${truncated ? "Some of it was too long to keep. " : ""}${output.length ? "" : "No answer was kept. "}Removed ${when(expires_ms)}.`, "hint"));
  } catch (error) { place.replaceChildren(text("p", error.message, "bad")); }
}
function requestDetails(row) {
  const facts = [
    ["Result", isStopped(row) ? "A guardrail stopped the answer. The provider had written it, so it costs as usual." : OUTCOMES[row.outcome]?.[2] || row.outcome], ["Time", new Date(row.started_ms).toLocaleString(undefined, { dateStyle: "medium", timeStyle: "medium" })], ["Took", row.took_ms === null ? null : took(row)], ["Key", row.app], ["Team", row.team], ["User", row.user], ["Customer", row.customer], ["Tags", row.tags?.join(", ")],
    ...(row.provider === "mcp" ? [["Tool", row.model]] : row.provider === "a2a" ? [["Agent", row.model]] : [["Model", [row.provider, row.model].filter(Boolean).join(", ")], ["Route", row.route]]),
    ["Held at first", row.reserved_micros === null ? null : usd(row.reserved_micros)], ["Cost", row.cost_micros === null ? null : usd(row.cost_micros)],
    ["Tokens", row.usage && `${count(row.usage.input)} in, ${count(row.usage.cache_read)} from cache, ${count(row.usage.cache_write + row.usage.cache_write_1h)} to cache, ${count(row.usage.output)} out`],
    ["Guardrails", row.guardrails?.map(railNote).join("; ")],
    ["Provider's status", row.provider_status], ["Provider's request ID", row.provider_request_id], ["Retry of", row.retry_of], ["Request ID", row.id],
  ].filter(([, value]) => value);
  const correct = admin() && (/estimate/.test(row.outcome) || (row.outcome === "unresolved" && Date.now() - row.started_ms > 2 * 86400000)) && button("Correct the cost", () => {
    box.close();
    form("Correct the cost", [field("What the provider charged, in dollars", "cost", { type: "number", min: 0, step: "any", required: true, value: dollars(row.cost_micros) })],
      "Save cost", async (fields) => {
        await api(`requests/${path(row.id)}/reconcile`, "POST", { cost_micros: Math.round(Number(fields.cost.value) * 1e6) });
        say("Cost saved");
      });
  });
  const said = el("div", { className: "stack" });
  readText(row, said);
  const box = dialog("Request", el("dl", {}, facts.map(([name, value]) => [text("dt", name), text("dd", String(value))])), said,
    el("div", { className: "end" }, correct || null, row.provider === "a2a" ? button("Its other requests", () => { box.close(); showRequests({ kind: "agents", model: row.model }); }) : null, row.chain ? button("Show its chain", () => { box.close(); chainDetails(row.chain); }) : null, button("Close", () => box.close(), "primary")));
}

let keySearch = "";
function keysPage() {
  const mine = (key) => key.source === "key" && active(key) && (admin() || key.user === me.name || (key.team && leads(key.team)));
  const rows = data.apps.filter((key) => [key.app, key.team, key.user].some((value) => value?.toLowerCase().includes(keySearch)))
    .sort((a, b) => active(b) - active(a));
  const list = () => table([["Name"], ["Budget"], ["Limits"], ["Models"], [""]], rows.map((key) => {
    const state = key.source === "config" ? "From the config file" : key.revoked_ms ? "Revoked" : !active(key) ? "Expired" : key.blocked ? "Blocked" : key.expires_ms ? `Until ${when(key.expires_ms)}` : null;
    const allowed = key.allowed_routes.includes("*") ? "All" : key.allowed_routes.slice(0, 3).join(", ") + (key.allowed_routes.length > 3 ? ` and ${key.allowed_routes.length - 3} more` : "");
    const shares = [key.team && `Team ${key.team}`, key.user].filter(Boolean).join(", ");
    return [[text("span", key.app, "name"), shares ? small(shares) : null, key.tags?.length ? small(`Tags ${key.tags.join(", ")}`) : null, key.note ? small(key.note) : null,
      state ? el("small", { textContent: state, className: key.blocked ? "bad" : "" }) : null],
      gauges(key, key.team || key.user ? "Shares its team's or user's budget" : undefined),
      [rates(key).map((line) => text("div", line)), narrower(key.per_model)], allowed,
      mine(key) ? [button("Edit", () => keyForm(key), "plain"), admin() || !key.user || key.user === me.name ? button("New secret", () => rotate(key), "plain") : null,
        key.blocked ? (admin() ? button("Allow again", () => block(key, false), "plain") : null) : button("Block", () => block(key, true), "plain"),
        button("Revoke", () => confirm(`Revoke ${key.app}?`, "Requests with this key are refused from now on. This can't be undone. Its spending stays in the records.", "Revoke key",
          async () => { await api(`keys/${path(key.app)}`, "DELETE"); say(`Revoked ${key.app}`); }), "plain danger")] : null];
  }), keySearch ? "No key matches." : "No keys yet.");
  const panel = el("section", { className: "panel" }, list(), rows.length ? gaugeKey() : null);
  return [
    top("Keys", field("Find", "find", { type: "search", value: keySearch, onchange: (event) => { keySearch = event.target.value.trim().toLowerCase(); show(); } }),
      canMakeKeys() ? button("New key", () => keyForm(null), "primary") : null),
    panel,
  ];
}
async function block(key, blocked) {
  try {
    await api(`keys/${path(key.app)}`, "PATCH", { blocked });
    say(blocked ? `Blocked ${key.app}` : `${key.app} works again`);
    show();
  } catch (error) { problem(error.message); }
}
async function keyForm(key) {
  const [teams, users, servers, rails, agents] = await Promise.all([api("teams"), api("users"), mcpServers(), allRails(), agentList()]);
  const none = [["", "None"]];
  const teamNames = teams.map(({ team }) => team.name);
  const userNames = admin() ? users.map((user) => user.name) : [me.name];
  const owner = key ? null : el("div", { className: "fields" },
    field("Name", "name", { required: true, pattern: "[A-Za-z0-9._\\-]{1,64}", autocomplete: "off", title: "Letters, digits, dots, dashes and underscores" }),
    field("Team", "team", { options: [...(me.needs_team ? [] : none), ...teamNames.map((name) => [name, name])], value: me.needs_team || !admin() && teamNames.length === 1 ? teamNames[0] : "" }, "Shares the team's limits and counts toward its spending"),
    field("User", "user", { options: [...(admin() || teamNames.some(leads) ? none : []), ...userNames.map((name) => [name, name])], value: admin() ? "" : me.name }, "Shares the person's limits"));
  form(key ? `Edit ${key.app}` : "New key", [
    owner,
    limitFields(key || (admin() ? { daily_budget_micros: 5e6, requests_per_minute: 60 } : {}), "The key stops before it passes any of these. Leave all empty to use only the limits of its team or user."),
    admin() ? check("May work without a budget. What it spends is counted all the same", "no_budget", key?.no_budget) : null,
    modelFields(key?.allowed_routes, "All models, also new ones"),
    toolFields(key?.allowed_mcp, servers, "What its team and user may use"),
    agentFields(key?.allowed_agents, agents, "What its team and user may use"),
    railFields(key?.guardrails, rails, "Besides those that check every request"),
    !key || admin() ? modelRows(key?.per_model) : null,
    el("details", {}, text("summary", "More settings"), el("div", { className: "fields" },
      field("Answer repeats from memory, seconds", "cache", { type: "number", min: 0, max: 86400, value: key?.cache_ttl_seconds || 0 }, "0 turns this off"),
      field("Also for similar questions, from", "similar", { type: "number", min: 0.5, max: 1, step: "any", placeholder: "Off", value: key?.cache_similarity ?? "" }, "0.95 needs almost the same meaning. Works if the config names a semantic_route"),
      key ? null : field("Stop working after, days", "days", { type: "number", min: 1, placeholder: "Never" }),
      field("Tags", "tags", { value: (key?.tags || []).join(", "), autocomplete: "off" }, "Separate them with commas. Usage is added up for each tag, and groups whose models have tags use only those that match")),
      el("div", { className: "fields one" }, field("Note", "note", { rows: 2, value: key?.note || "" })),
      admin() && (agents.length || key?.needs_pass) ? check("Only with the pass of a call to an agent, so that everything counts for whoever called it", "needs_pass", key?.needs_pass) : null,
      admin() ? [key ? raiseFields(key.temporary_budget) : el("div", { className: "fields one" }, field("The key itself", "chosen", { autocomplete: "off", minLength: 32, placeholder: "Random", spellcheck: false }, "Only to keep a key that clients already have")),
        key ? resetFor("key", key.app) : null] : null),
  ], key ? "Save changes" : "Make key", async (fields) => {
    const settings = { ...readLimits(fields), allowed_routes: readModels(fields, ["*"]), allowed_mcp: readTools(fields, key?.allowed_mcp), allowed_agents: readAgents(fields, key?.allowed_agents), guardrails: readRails(), cache_ttl_seconds: Number(fields.cache.value) || 0,
      cache_similarity: Number(fields.similar.value) || null, tags: commas(fields.tags), note: fields.note.value.trim(),
      ...(fields.no_budget ? { no_budget: fields.no_budget.checked } : {}),
      ...(fields.needs_pass ? { needs_pass: fields.needs_pass.checked } : {}),
      ...(!key || admin() ? { per_model: readRows("per_model") } : {}), ...(key && admin() ? { temporary_budget: readRaise(fields, key.temporary_budget) } : {}) };
    if (key) {
      await api(`keys/${path(key.app)}`, "PATCH", settings);
      say(`Saved ${key.app}`);
      return null;
    }
    const days = whole(fields.days);
    const made = await api("keys", "POST", { name: fields.name.value, key: fields.chosen?.value.trim() || null, expires_ms: days ? Date.now() + days * DAY : null,
      settings: { ...settings, team: fields.team.value || null, user: fields.user.value || null } });
    return () => secret(`Key ${made.name}`, made.key, settings.allowed_routes, servers.length > 0);
  });
}
function rotate(key) {
  confirm(`Make a new secret for ${key.app}?`, "The old one stops working at once. Limits and spending stay as they are.", "Make new secret", async () => {
    const made = await api(`keys/${path(key.app)}/rotate`, "POST");
    return () => secret(`New secret for ${made.name}`, made.key, key.allowed_routes);
  });
}
function secret(title, key, allowed, tools = false) {
  const base = location.origin;
  const model = allowed.find((name) => !name.endsWith("*")) || modelNames().find((name) => !name.endsWith("*")) || "MODEL";
  const box = dialog(title,
    text("p", "Copy the key now. RelayOrb keeps only a fingerprint of it, so nobody can see it again."), copyable("Key", key),
    el("details", {}, text("summary", "How to use it"), el("div", { className: "panel" },
      copyable("Claude Code", `ANTHROPIC_BASE_URL=${base} ANTHROPIC_AUTH_TOKEN=${key} claude`),
      copyable("Codex", `RELAYORB_KEY=${key} codex -c 'model_provider="relayorb"' -c 'model_providers.relayorb={name="RelayOrb",base_url="${base}/v1",env_key="RELAYORB_KEY",wire_api="responses"}'`),
      copyable("OpenAI SDKs", `OPENAI_BASE_URL=${base}/v1 OPENAI_API_KEY=${key}`),
      tools ? copyable("MCP tools in Claude Code", claudeTools(base, key)) : null,
      copyable("curl", `curl ${base}/v1/chat/completions -H "Authorization: Bearer ${key}" \\\n  -d '{"model":"${model}","messages":[{"role":"user","content":"Hello"}]}'`))),
    el("div", { className: "end" }, button("Done", () => box.close(), "primary")));
}

async function teamsPage() {
  const teams = await api("teams");
  return [
    top("Teams", runsAny() ? button("New team", () => teamForm(null), "primary") : null),
    el("section", { className: "panel" }, table([["Name"], ["Budget"], ["Limits"], ["Members"], [""]], teams.map(({ team, members }) => [
      [text("span", team.name, "name"), team.organization ? small(`in ${team.organization}`) : null, team.allowed_routes?.length ? small(team.allowed_routes.join(", ")) : null],
      gauges(team), [rates(team).map((line) => text("div", line)), narrower(team.per_model), says(team.per_member) ? small(`Each member: ${says(team.per_member)}`) : null, narrower(team.members)],
      members.length ? members.map((member) => text("div", member.name + (member.role === "lead" ? " (lead)" : ""))) : "Nobody",
      [leads(team.name) ? button("Members", () => membersForm(team.name), "plain") : null, (admin() || (team.organization && runs(team.organization))) ? [button("Edit", () => teamForm(team), "plain"),
        button("Remove", () => confirm(`Remove team ${team.name}?`, "Its keys stop working for good. Its members stay, and its spending stays in the records.", "Remove team",
          async () => { await api(`teams/${path(team.name)}`, "DELETE"); say(`Removed ${team.name}`); }), "plain danger")] : null],
    ]), runsAny() ? "No teams yet. A team's keys share its budget, and its leads manage its keys and members." : "You aren't in a team."),
    teams.length ? gaugeKey() : null),
  ];
}
async function teamForm(team) {
  const [servers, rails, people, agents, above] = await Promise.all([mcpServers(), allRails(), api("users"), agentList(), api("organizations")]);
  const inside = above.map(({ organization }) => organization.name);
  form(team ? `Edit ${team.name}` : "New team", [
    el("div", { className: "fields" }, team ? null : field("Name", "name", { required: true, pattern: "[A-Za-z0-9._\\-]{1,64}", autocomplete: "off", title: "Letters, digits, dots, dashes and underscores" }),
      inside.length ? field("Organization", "organization", { options: [...(admin() ? [["", "None"]] : []), ...inside.map((name) => [name, name])], value: team?.organization || (admin() ? "" : inside[0]) }, "Its limits hold for the team as well") : null),
    limitFields(team?.limits || {}, "All keys of the team together stay within these."), modelFields(team?.allowed_routes, "All models"),
    toolFields(team?.allowed_mcp, servers, "What each key may use"), agentFields(team?.allowed_agents, agents, "What each key may use"),
    railFields(team?.guardrails, rails, "For all keys of the team, besides those that check every request"),
    modelRows(team?.per_model),
    el("details", { open: Boolean(says(team?.per_member)) }, text("summary", "Limits for each member"), text("p", "What one person can use of the team's money, with all their keys in it.", "hint"),
      el("div", { id: "per-member" }, limitRow("each", "", team?.per_member))),
    limitRows("Other limits for some members", "members", team?.members, people.map((user) => user.name), "These replace the limits for each member.", "Person"),
    team ? el("details", {}, text("summary", "More settings"), raiseFields(team.limits?.temporary_budget), resetFor("team", team.name)) : null,
  ], team ? "Save changes" : "Add team", async (fields) => {
    const name = team?.name || fields.name.value;
    await api(`teams/${path(name)}`, "PUT", { limits: { ...readLimits(fields), temporary_budget: team ? readRaise(fields, team.limits?.temporary_budget) : null },
      per_model: readRows("per_model"), per_member: $("dialog #per-member > fieldset").read(), members: readRows("members"), allowed_routes: readModels(fields, []), allowed_mcp: readTools(fields, team?.allowed_mcp), allowed_agents: readAgents(fields, team?.allowed_agents), guardrails: readRails(), organization: fields.organization?.value || null });
    if (!admin()) me = await api("me");
    say(`Saved ${name}`);
  });
}
async function organizationsPage() {
  const all = await api("organizations");
  return [
    top("Organizations", admin() ? button("New organization", () => organizationForm(null), "primary") : null),
    el("section", { className: "panel" }, table([["Name"], ["Budget"], ["Limits"], ["Teams"], ["Admins"], [""]], all.map(({ organization: one, teams, admins }) => [
      [text("span", one.name, "name"), one.disabled ? el("small", { textContent: "Access is off", className: "bad" }) : null, one.note ? small(one.note) : null, one.allowed_routes?.length ? small(one.allowed_routes.join(", ")) : null],
      gauges(one), [rates(one).map((line) => text("div", line)), narrower(one.per_model)],
      teams.length ? teams.map((name) => text("div", name)) : "None", admins.length ? admins.map((name) => text("div", name)) : "Nobody",
      admin() ? [button("Edit", () => organizationForm(one, admins), "plain"),
        button("Remove", () => confirm(`Remove organization ${one.name}?`, teams.length ? "Move or remove its teams first." : "Its spending stays in the records.", "Remove organization",
          async () => { await api(`organizations/${path(one.name)}`, "DELETE"); say(`Removed ${one.name}`); }), "plain danger")] : null,
    ]), "No organizations yet. An organization holds several teams to limits that they share, and its admins manage those teams."),
    all.length ? gaugeKey() : null),
  ];
}
async function organizationForm(one, admins = []) {
  const [servers, rails, agents, users] = await Promise.all([mcpServers(), allRails(), agentList(), api("users")]);
  const people = users.filter((user) => user.role === "member" || admins.includes(user.name));
  form(one ? `Edit ${one.name}` : "New organization", [
    el("div", { className: "fields" }, one ? null : field("Name", "name", { required: true, pattern: "[A-Za-z0-9._\\-]{1,64}", autocomplete: "off", title: "Letters, digits, dots, dashes and underscores" }),
      one ? field("Access", "access", { options: [["on", "On"], ["off", "Off"]], value: one.disabled ? "off" : "on" }, "Off stops the keys of all its teams") : null,
      field("Note", "note", { value: one?.note || "", autocomplete: "off" })),
    limitFields(one?.limits || {}, "All its teams together stay within these."), modelFields(one?.allowed_routes, "All models"),
    toolFields(one?.allowed_mcp, servers, "What each team may use"), agentFields(one?.allowed_agents, agents, "What each team may use"),
    railFields(one?.guardrails, rails, "For all its teams, besides those that check every request"),
    modelRows(one?.per_model),
    people.length ? el("fieldset", {}, text("legend", "Admins"), text("p", "They make and manage its teams within these limits.", "hint"),
      el("div", { className: "checks" }, people.map((user) => el("label", {}, el("input", { type: "checkbox", name: "admin", value: user.name, checked: admins.includes(user.name) }), user.name)))) : null,
    one ? el("details", {}, text("summary", "More settings"), raiseFields(one.limits?.temporary_budget), resetFor("organization", one.name)) : null,
  ], one ? "Save changes" : "Add organization", async (fields) => {
    const name = one?.name || fields.name.value;
    await api(`organizations/${path(name)}`, "PUT", { limits: { ...readLimits(fields), temporary_budget: one ? readRaise(fields, one.limits?.temporary_budget) : null }, note: fields.note.value.trim(), disabled: fields.access?.value === "off",
      per_model: readRows("per_model"), allowed_routes: readModels(fields, []), allowed_mcp: readTools(fields, one?.allowed_mcp), allowed_agents: readAgents(fields, one?.allowed_agents), guardrails: readRails() });
    const chosen = [...document.querySelectorAll("dialog [name=admin]:checked")].map((box) => box.value);
    for (const user of people.filter((user) => chosen.includes(user.name) !== admins.includes(user.name))) {
      const who = user.name;
      const now = userSettings(user), organizations = (user.organizations || []).filter((other) => other !== name);
      await api(`users/${path(who)}`, "PUT", { ...now, organizations: chosen.includes(who) ? [...organizations, name] : organizations, was: now });
    }
    say(`Saved ${name}`);
  });
}
async function membersForm(name) {
  const members = (await api("teams")).find(({ team }) => team.name === name)?.members || [];
  const act = (work) => async () => { try { await work(); box.close(); membersForm(name); } catch (error) { wrong.textContent = error.message; wrong.hidden = false; } };
  const wrong = el("p", { className: "problem", role: "alert", hidden: true });
  const who = field("Person", "who", { type: "email", autocomplete: "off", required: true }, admin() || runsAny() ? "" : "An admin adds people to the gateway first.");
  const role = field("Role", "role", { options: [["member", "Member"], ["lead", "Lead"]], value: "member" });
  const put = (person, role) => api(`teams/${path(name)}/members/${path(person)}`, "PUT", { role });
  const box = dialog(`Members of ${name}`,
    table([["Name"], ["Role"], [""]], members.map((member) => {
      const other = member.role === "lead" ? "member" : "lead";
      return [text("span", member.name, "name"), member.role === "lead" ? "Lead" : "Member",
        [button(`Make ${other}`, act(() => put(member.name, other)), "plain"),
          button("Remove", act(() => api(`teams/${path(name)}/members/${path(member.name)}`, "DELETE")), "plain danger")]];
    }), "Nobody yet."),
    text("p", "Leads manage the team's keys and members. Removing someone also ends their keys in this team.", "hint"),
    wrong, el("div", { className: "fields" }, who, role),
    el("div", { className: "end" }, button("Add to team", act(() => put($("input", who).value.trim().toLowerCase(), $("select", role).value))), button("Done", () => box.close(), "primary")));
}

const ROLES = { member: "Member", viewer: "Viewer", admin: "Admin" };
async function usersPage() {
  const users = await api("users");
  return [
    top("Users", admin() ? button("Add user", () => userForm(null), "primary") : null),
    el("section", { className: "panel" }, searchable("users", [["Name"], ["Role"], ["Budget"], ["Teams"], [""]], users, (user) => [user.name, ROLES[user.role], user.disabled ? "access is off" : "", ...Object.keys(user.teams || {}), ...(user.organizations || [])], (user) => [
      [text("span", user.name, "name"), user.disabled ? el("small", { textContent: "Access is off", className: "bad" }) : null], ROLES[user.role],
      [gauges(user), rates(user).map((line) => small(line)), narrower(user.per_model)],
      Object.entries(user.teams || {}).map(([team, role]) => text("div", team + (role === "lead" ? " (lead)" : ""))).concat((user.organizations || []).map((name) => text("div", `${name} (admin)`))),
      admin() ? [button("Edit", () => userForm(user), "plain"), user.disabled ? null : button("Sign-in link", () => linkFor(user.name), "plain"),
        button("Remove", () => confirm(`Remove ${user.name}?`, "Their keys and sessions stop working for good. Their spending stays in the records.", "Remove user",
          async () => { await api(`users/${path(user.name)}`, "DELETE"); say(`Removed ${user.name}`); }), "plain danger")] : null,
    ], "No users yet. Add people to give them their own budget, keys and sign-in."),
    users.length ? gaugeKey() : null),
  ];
}
// What a change of a user starts from, so that it can't undo someone else's.
const userSettings = (user) => ({ role: user.role, limits: user.limits || {}, per_model: user.per_model || {}, allowed_routes: user.allowed_routes || [], allowed_mcp: user.allowed_mcp ?? null, allowed_agents: user.allowed_agents ?? null, guardrails: user.guardrails || [], teams: user.teams || {}, organizations: user.organizations || [], personal_keys: !!user.personal_keys, disabled: !!user.disabled });
async function userForm(user) {
  const [servers, rails, agents] = await Promise.all([mcpServers(), allRails(), agentList()]);
  form(user ? `Edit ${user.name}` : "Add user", [
    el("div", { className: "fields" },
      user ? null : field("Email address", "name", { required: true, autocomplete: "off", maxLength: 128 }),
      field("Role", "role", { options: Object.entries(ROLES), value: user?.role || "member" }, "Members see and manage their own keys. Viewers see everything. Admins change everything."),
      user ? field("Access", "access", { options: [["on", "On"], ["off", "Off"]], value: user.disabled ? "off" : "on" }, "Off stops their keys and signs them out") : null),
    limitFields(user?.limits || {}, "All keys of this person together stay within these."), modelFields(user?.allowed_routes, "All models"),
    toolFields(user?.allowed_mcp, servers, "What each key may use"), agentFields(user?.allowed_agents, agents, "What each key may use"),
    railFields(user?.guardrails, rails, "For all keys of this person, besides those that check every request"),
     modelRows(user?.per_model),
    el("details", {}, text("summary", "More settings"), check("May also have keys outside their teams, which don't count toward a team's budget", "personal_keys", user?.personal_keys),
      user ? [raiseFields(user.limits?.temporary_budget), resetFor("user", user.name)] : null),
  ], user ? "Save changes" : "Add user", async (fields) => {
    const name = user?.name || fields.name.value.trim().toLowerCase();
    await api(`users/${path(name)}`, "PUT", { role: fields.role.value, limits: { ...readLimits(fields), temporary_budget: user ? readRaise(fields, user.limits?.temporary_budget) : null },
      per_model: readRows("per_model"), allowed_routes: readModels(fields, []), allowed_mcp: readTools(fields, user?.allowed_mcp), allowed_agents: readAgents(fields, user?.allowed_agents), guardrails: readRails(),
      teams: user?.teams || {}, disabled: fields.access?.value === "off", personal_keys: fields.personal_keys.checked,
      organizations: user?.organizations || [], ...(user && { was: userSettings(user) }) });
    say(`Saved ${name}`);
    return user ? null : () => linkFor(name);
  });
}
async function linkFor(name) {
  try {
    const made = await api(`users/${path(name)}/link`, "POST");
    const box = dialog(`Sign-in link for ${name}`, text("p", "Send this to them. It works once, within 24 hours."), copyable("Link", location.origin + made.path),
      el("div", { className: "end" }, button("Done", () => box.close(), "primary")));
  } catch (error) { problem(error.message); }
}

async function modelsPage() {
  const { routes, pools, prices: { routes: priced, list } } = data;
  const perMillion = (price, name, extra) => {
    const long = price.prices.long_context;
    if (price.prices[name] === undefined) return "–";
    return [usd(price.prices[name]), price.prices[extra] !== undefined ? small(`${usd(price.prices[extra])} cached`) : null,
      long ? small(`${usd(long[name])} above ${count(long.above_input_tokens)}`) : null];
  };
  const from = ({ listing, prices, by_hand }) => {
    if (!listing) return by_hand ? "Set by hand" : prices.input_micros_per_million || prices.output_micros_per_million ? "As the provider's own" : "Free, on your network";
    const age = listing.age_days === 0 ? "today" : listing.age_days === 1 ? "yesterday" : `${listing.age_days} days ago`;
    return [el("a", { href: listing.source, target: "_blank", rel: "noreferrer", textContent: "Provider's price page" }), small(`Checked ${age}`)];
  };
  // One of the config file can be changed here, and put back.
  const change = (kind, name, edit, own, inFile) => [button("Edit", edit, "plain"), !inFile ? null : !own ? text("div", "In the config file", "hint") : text("div", "Changed here", "hint"),
    !own ? null : inFile ? button("Put back", () => confirm(`Put ${name} back?`, "What the config file says about it counts again.", "Put back", async () => { await api(`${kind}/${path(name)}`, "DELETE"); say(`${name} is as in the config file`); }), "plain")
    : button("Remove", () => confirm(`Remove ${name}?`, "Requests for it are refused from now on.", "Remove", async () => { await api(`${kind}/${path(name)}`, "DELETE"); say(`Removed ${name}`); }), "plain danger")];
  const groups = Object.entries(pools);
  const saved = admin() ? await api("provider-keys") : [];
  return [
    top("Models", admin() ? [routes.length ? button("Check models", checkModels) : null, button("New group", () => poolForm(null)), button("Add model", () => routeForm(null)), button("Connect a provider", connectForm, "primary")] : null),
    el("section", { className: "panel" }, table([["Name"], ["Provider"], ["In, per million", "num"], ["Out, per million", "num"], ["Price"], [""]], routes.map((route) => {
      const price = priced[route.name] || {};
      const actions = admin() ? change("routes", route.name, () => routeForm(route), route.managed, route.in_file) : null;
      const name = [text("span", route.name, "name"), route.model === route.name ? null : small(route.model),
        route.fallbacks?.length ? small(`then ${route.fallbacks.join(", ")}`) : null, doing(route)];
      if (route.stands_for !== null) return [name, route.provider, "–", "–", `${plural(route.stands_for, "model")} from the price list`, actions];
      if (!price.prices) return [name, route.provider, "–", "–", text("span", price.error || "Not loaded yet", "bad"), actions];
      return [name, route.provider, perMillion(price, "input_micros_per_million", "cache_read_micros_per_million"), perMillion(price, "output_micros_per_million"), from(price), actions];
    }), "No models yet."),
    text("p", list.refreshes ? `Prices update every day. This list is from ${list.published.slice(0, 10)}.` : "Daily price updates are off.", "hint")),
    admin() ? el("section", { className: "panel" }, el("div", { className: "top" }, text("h2", "Provider keys"), button("Add provider key", () => providerKeyForm(null))),
      text("p", "Keys entered here are encrypted and work at once. A key that is set where the gateway runs counts first.", "hint"),
      table([["Name"], ["State"], [""]], saved.map((key) => [text("span", key.name, "name"),
        !key.readable ? text("span", "Can't be read, because the admin key has changed. Enter it again.", "bad") : key.used ? text("span", "In use", "good") : text("span", "Not used, because it is also set where the gateway runs", "hint"),
        [button("Replace", () => providerKeyForm(key.name), "plain"),
          button("Remove", () => confirm(`Remove ${key.name}?`, "Models that need it stop working at once.", "Remove key", async () => { await api(`provider-keys/${path(key.name)}`, "DELETE"); say(`Removed ${key.name}`); }), "plain danger")]]), "No keys entered here yet.")) : null,
    groups.length ? el("section", { className: "panel" }, text("h2", "Groups"),
      text("p", "Requests for a group are spread over its models by weight, and move on when one fails.", "hint"),
      table([["Name"], ["Models and weights"], ["If all fail"], [""]], groups.map(([name, pool]) => [text("span", name, "name"),
        [Object.entries(pool.routes).map(([route, weight]) => text("div", `${route}, ${weight}${pool.hard_routes?.includes(route) ? ", hard prompts" : ""}`)),
          pool.strategy ? small(STRATEGIES[pool.strategy]) : null, pool.session_affinity ? small("Keeps conversations together") : null, pool.mirror ? small(`Copies ${pool.mirror.percent}% to ${pool.mirror.route}`) : null], (pool.fallbacks || []).join(", ") || "–",
        admin() ? change("pools", name, () => poolForm(name), data.managed_pools?.includes(name), data.file_pools?.includes(name)) : null]), "")) : null,
    accessLists().length || admin() ? el("section", { className: "panel" }, el("div", { className: "top" }, text("h2", "Access lists"), admin() ? button("New access list", () => accessForm(null)) : null),
      text("p", "One name for several models. Give it to keys, teams and users, and change what they may use in one place.", "hint"),
      table([["Name"], ["Models"], [""]], Object.entries(data.model_groups).map(([name, parts]) => [text("span", name, "name"), parts.join(", ") || "Nothing",
        admin() ? (data.managed_model_groups.includes(name) ? change("model-groups", name, () => accessForm(name), true) : text("span", "In the config file", "hint")) : null]), "No access lists yet.")) : null,
  ];
}
// What is known about whether a model works, from the last check or from requests.
function doing({ name, check, cooling }) {
  if (check?.working === false) return el("small", { className: "bad", textContent: `Doesn't work${check.message ? `: ${check.message}` : ""}`, title: when(check.checked_ms) });
  if (cooling) return el("small", { className: "warn", textContent: "Failed just now" });
  if (check?.working) return el("small", { className: "good", textContent: check.milliseconds ? `Works, answered in ${count(check.milliseconds)} ms` : "Works", title: when(check.checked_ms) });
  // The price column already says why such a model can't be used.
  return check?.message && !data.prices.routes[name]?.error ? small(`Not checked: ${check.message}`) : null;
}
async function checkModels(event) {
  const pressed = event.target;
  pressed.disabled = true;
  pressed.textContent = "Checking…";
  try {
    const { routes } = await api("health", "POST", {});
    const bad = routes.filter((route) => route.working === false).length;
    say(bad ? `${plural(bad, "model")} of ${count(routes.length)} ${bad === 1 ? "doesn't" : "don't"} work` : `${plural(routes.filter((route) => route.working).length, "model")} checked`);
    await show();
  } catch (error) {
    problem(error.message);
  }
  pressed.disabled = false;
  pressed.textContent = "Check models";
}
async function providerKeyForm(name) {
  const providers = name ? [] : (await api("providers")).filter((one) => one.key_env && !one.outside);
  const other = field("Name of the variable", "other", { autocomplete: "off", spellcheck: false, placeholder: "RELAYORB_ROUTE_…" }, "What a model or log destination names. It starts with RELAYORB_ROUTE_, RELAYORB_LOG_ or RELAYORB_GUARDRAIL_.");
  const whose = name ? null : field("Provider", "whose", { options: [...providers.map((one) => [one.key_env, one.title]), ["", "Something else"]] });
  if (whose) {
    const follow = () => { other.hidden = Boolean($("select", whose).value); };
    $("select", whose).addEventListener("change", follow);
    follow();
  }
  form(name ? `Replace ${name}` : "Add provider key", [
    whose, name ? null : other,
    field("Key", "value", { type: "password", required: true, autocomplete: "new-password", spellcheck: false }, "Saved encrypted, and never shown again."),
  ], "Save key", async (fields) => {
    const title = name || fields.whose.value || fields.other.value.trim();
    if (!title) throw new Error("Name the variable.");
    await api(`provider-keys/${path(title)}`, "PUT", { value: fields.value.value });
    say(`Saved ${title}`);
  });
}
function accessForm(name) {
  const now = name ? data.model_groups[name] : [];
  form(name ? `Edit ${name}` : "New access list", [
    name ? null : field("Name", "name", { required: true, autocomplete: "off", maxLength: 200 }),
    picker("Models", "part", now.map((model) => [model]), [...new Set([...modelNames(), ...singleModels()])], ""),
  ], name ? "Save changes" : "Add access list", async (fields) => {
    const routes = picked("part").map(([model]) => model);
    if (!routes.length) throw new Error("Add at least one model.");
    const title = name || fields.name.value.trim();
    await api(`model-groups/${path(title)}`, "PUT", { routes });
    say(`Saved ${title}`);
  });
}

// The customers of the apps, and tags. Both exist as soon as a request names them.
async function customersPage() {
  const [customers, tags, byCustomer, byTag] = await Promise.all([api("customers"), api("tags"), api("usage?days=30&by=customer"), api("usage?days=30&by=tag")]);
  const spent = (rows) => {
    const all = new Map();
    for (const row of rows) all.set(row.name, (all.get(row.name) || 0) + row.spent_micros);
    return all;
  };
  const merged = (set, usage) => {
    const known = new Set(set.map((one) => one.name));
    const others = [...usage].filter(([name]) => name && !known.has(name)).sort((a, b) => b[1] - a[1]);
    return [...set.map((one) => ({ ...one, own: true })), ...others.slice(0, 200).map(([name]) => ({ name, limits: {} }))];
  };
  const list = (kind, title, all, usage, empty) => table([["Name"], ["Budget"], ["Limits"], ["Spent in 30 days", "num"], [""]], all.map((one) => {
    const settings = { limits: one.limits, blocked: one.blocked, note: one.note };
    const put = (change) => api(`${kind}s/${path(one.name)}`, "PUT", { ...settings, ...change });
    return [[text("span", one.name, "name"), one.note ? small(one.note) : null, one.blocked ? el("small", { textContent: "Blocked", className: "bad" }) : null],
      budgets(one).length ? gauges(one) : "–", rates(one).map((line) => text("div", line)), usd(usage.get(one.name) || 0),
      [button("Requests", () => { showRequests({ [kind]: one.name }); }, "plain"),
        admin() ? [button("Limits", () => labelForm(kind, one), "plain"),
          kind === "customer" ? button(one.blocked ? "Allow again" : "Block", async () => { try { await put({ blocked: !one.blocked }); say(one.blocked ? `${one.name} is served again` : `Blocked ${one.name}`); show(); } catch (error) { problem(error.message); } }, "plain") : null,
          one.own ? button("Remove", () => confirm(`Remove the settings of ${one.name}?`, kind === "customer" ? "The usual limits for customers count again. Its spending stays in the records." : "Its limits end. Its spending stays in the records.", "Remove settings",
            async () => { await api(`${kind}s/${path(one.name)}`, "DELETE"); say(`Removed ${one.name}`); }), "plain danger") : null] : null]];
  }), empty);
  const usual = says(data.whole?.per_customer);
  return [
    top("Customers and tags"),
    el("section", { className: "panel" }, el("div", { className: "top" }, text("h2", "Customers"), admin() ? button("Add customer", () => labelForm("customer", null)) : null),
      text("p", usual ? `Everyone without limits of their own gets ${usual}. Change that under Settings.` : "Customers without limits of their own have none. Set the usual ones under Settings.", "hint"),
      list("customer", "Customers", merged(customers, spent(byCustomer)), spent(byCustomer), "No request has named a customer yet. Apps do that with the user field, or the x-relayorb-customer header.")),
    el("section", { className: "panel" }, el("div", { className: "top" }, text("h2", "Tags"), admin() ? button("Add tag", () => labelForm("tag", null)) : null),
      list("tag", "Tags", merged(tags, spent(byTag)), spent(byTag), "No tags yet. Put them on a key, or send them in the x-relayorb-tags header.")),
  ];
}
function labelForm(kind, one) {
  form(one ? `Limits of ${one.name}` : `Add ${kind}`, [
    one ? null : field("Name", "name", { required: true, autocomplete: "off", maxLength: 200 }, kind === "customer" ? "As the apps send it" : ""),
    limitFields(one?.limits || {}, kind === "customer" ? "These replace the usual limits for customers." : "Everything with this tag together stays within these."),
    kind === "customer" ? field("Note", "note", { value: one?.note || "", autocomplete: "off" }) : null,
    one ? el("details", {}, text("summary", "More settings"), raiseFields(one.limits?.temporary_budget), resetFor(kind, one.name)) : null,
  ], "Save limits", async (fields) => {
    const name = one?.name || fields.name.value.trim();
    await api(`${kind}s/${path(name)}`, "PUT", { limits: { ...readLimits(fields), temporary_budget: one ? readRaise(fields, one.limits?.temporary_budget) : null },
      ...(kind === "customer" ? { note: fields.note.value.trim(), blocked: Boolean(one?.blocked) } : {}) });
    say(`Saved ${name}`);
  });
}
async function routeForm(route) {
  const providers = await api("providers");
  const now = route?.settings || { provider: providers.find((one) => one.ready)?.name || providers[0].name };
  const others = singleModels().filter((name) => name !== route?.name);
  const price = now.prices || now.unlisted?.prices || {};
  const known = el("datalist", { id: "known-models" });
  const secret = field("API key", "secret", { type: "password", autocomplete: "new-password", spellcheck: false }, " ");
  const provider = field("Provider", "provider", { value: now.provider, options: providers.map((one) => [one.name, one.title + (one.ready ? "" : " (needs a key)")]) });
  const key = field("Variable with the key", "key_env", { value: now.key_env || "", autocomplete: "off" }, " ");
  const chosen = () => providers.find((one) => one.name === $("select", provider).value);
  const follow = () => {
    known.replaceChildren(...chosen().models.map((name) => el("option", { value: name })));
    $("input", key).placeholder = chosen().key_env || "None";
    $(".hint", key).textContent = "Leave empty to use the usual one.";
    secret.hidden = !chosen().key_env;
    $(".hint", secret).textContent = chosen().outside ? "Set where the gateway runs. Enter one only for another account or address." : chosen().ready ? "Saved. Enter another to replace it." : "Saved encrypted, and never shown again.";
  };
  $("select", provider).addEventListener("change", follow);
  follow();
  const number = (value) => ({ type: "number", min: 0, step: "any", value: value ?? "" });
  form(route ? `Edit ${route.name}` : "Add model", [
    el("div", { className: "fields" }, provider, field("Model", "model", { required: true, value: now.model || "", list: null, autocomplete: "off" }, "As the provider names it"), known,
      route ? null : field("Name for clients", "name", { placeholder: "Same as the model", autocomplete: "off" }), secret),
    el("details", { open: Boolean(route) }, text("summary", "More settings"), el("div", { className: "fields" }, key,
      field("Address", "base_url", { type: "url", value: now.base_url || "", placeholder: "The provider's own" }, "For Azure, your own servers and proxies"),
      field("Region", "region", { value: now.region || "" }, "For Bedrock, SageMaker, Vertex and watsonx"), field("Project", "project", { value: now.project || "" }, "For Vertex and watsonx"),
      field("Same price as", "price_as", { value: now.price_as || "" }, "For Azure deployments: the model behind it"),
      field("Longest prompt, tokens", "context", number(now.context_tokens)), field("Longest answer, tokens", "output", number(now.max_output_tokens)),
      field("Price in, $ per million", "price_in", number(price.input_micros_per_million === undefined ? "" : price.input_micros_per_million / 1e6), "Empty uses the price list. With * as the model, this is what models without a known price cost"),
      field("Price out, $ per million", "price_out", number(price.output_micros_per_million === undefined ? "" : price.output_micros_per_million / 1e6)),
      field("Retries", "retries", { type: "number", min: 0, max: 5, value: now.retries ?? 1 }),
      field("Temperature", "temperature", { type: "number", min: 0, max: 2, step: "any", value: now.defaults?.temperature ?? "" }, "For requests that set none"),
      tagField(now.tags, "Requests and keys choose by these in a group"),
      field("File searches in a request, at most", "file_searches", { type: "number", min: 0, max: 50, value: now.max_file_searches || 0 }, "For OpenAI and Azure. 0 turns vector stores off"),
      field("Pages fetched in a request, at most", "web_fetches", { type: "number", min: 0, max: 50, value: now.max_web_fetches || 0 }, "For Claude. 0 turns it off"),
      field("Run code at the provider", "run_code", { options: [["", "No"], ["yes", "Yes"]], value: now.run_code ? "yes" : "" }, "For OpenAI, Azure and Claude")),
      el("div", { className: "fields one" }, field("System prompt", "system", { rows: 2, value: now.defaults?.system || "" }, "For requests that have none"),
        field("Headers for the provider", "headers", { rows: 2, value: headerLines(now.headers), placeholder: "X-Team: ${RELAYORB_ROUTE_TEAM}", spellcheck: false },
          "One on each line. Keep secrets in variables that start with RELAYORB_ROUTE_ where the gateway runs.")),
      others.length ? picker("If it fails, try", "fallback", (now.fallbacks || []).map((name) => [name]), others) : null),
  ], route ? "Save changes" : "Add model", async (fields) => {
    const name = route?.name || fields.name.value.trim() || fields.model.value.trim();
    // Prices that this form doesn't show stay, such as those for images.
    const prices = { ...price }, micros = (input) => Math.round(Number(input.value) * 1e6);
    for (const [input, name] of [[fields.price_in, "input_micros_per_million"], [fields.price_out, "output_micros_per_million"]]) {
      if (input.value === "") delete prices[name]; else prices[name] = micros(input);
    }
    const one = (fields.price_in.value === "") !== (fields.price_out.value === "");
    if (one && !(price.input_micros_per_million !== undefined && price.output_micros_per_million === undefined)) throw new Error("Set both prices, or neither to use the price list.");
    const defaults = { ...now.defaults };
    if (fields.temperature.value === "") delete defaults.temperature; else defaults.temperature = Number(fields.temperature.value);
    if (fields.system.value.trim()) defaults.system = fields.system.value.trim(); else delete defaults.system;
    const settings = { ...now, defaults, headers: readHeaders(fields.headers), tags: commas(fields.tags), max_file_searches: Number(fields.file_searches.value) || 0, max_web_fetches: Number(fields.web_fetches.value) || 0, run_code: !!fields.run_code.value, provider: fields.provider.value, model: fields.model.value.trim(),
      key_env: fields.key_env.value.trim() || null, base_url: fields.base_url.value.trim() || null, region: fields.region.value.trim() || null,
      project: fields.project.value.trim() || null, price_as: fields.price_as.value.trim() || null, context_tokens: whole(fields.context), max_output_tokens: whole(fields.output),
      retries: Number(fields.retries.value), fallbacks: picked("fallback").map(([model]) => model), prices: Object.keys(prices).length ? prices : null, unlisted: null };
    if (settings.model.includes("*") && settings.prices) Object.assign(settings, { unlisted: { ...now.unlisted, prices }, prices: null });
    const info = chosen();
    // A key typed for another provider stays in the field, which is hidden then.
    if (info.key_env && fields.secret.value.trim()) {
      // The usual key goes only to the provider's own servers.
      if (!settings.key_env && (settings.base_url || info.outside)) settings.key_env = `RELAYORB_ROUTE_${name.toUpperCase().replace(/[^A-Z0-9]+/g, "_").slice(0, 50)}_${nameHash(name)}`;
      await api(`provider-keys/${path(settings.key_env || info.key_env)}`, "PUT", { value: fields.secret.value });
    }
    await api(`routes/${path(name)}`, "PUT", settings);
    say(`Saved ${name}`);
  });
  $("dialog [name=model]").setAttribute("list", "known-models");
}
/** Tells names apart that look the same in capital letters without signs. */
const nameHash = (name) => ([...name].reduce((hash, letter) => Math.imul(hash ^ letter.codePointAt(0), 16777619) >>> 0, 2166136261)).toString(36).toUpperCase();
const STRATEGIES = { weighted: "By their share", fastest: "The one that answered fastest lately", cheapest: "The cheapest for the request", least_busy: "The one with the fewest requests under way" };
function poolForm(name) {
  const pool = name ? data.pools[name] : { routes: {}, fallbacks: [] };
  const models = singleModels();
  form(name ? `Edit ${name}` : "New group", [
    name ? null : field("Name", "name", { required: true, autocomplete: "off" }),
    picker("Share of requests", "weight", Object.entries(pool.routes), models, "Models with twice the number get twice the requests.", true),
    field("Which one to choose", "strategy", { value: pool.strategy || "weighted", options: Object.entries(STRATEGIES) }, "The shares decide between equals"),
    check("Keep each conversation on one model", "affinity", pool.session_affinity),
    picker("If all of them fail, try", "fallback", (pool.fallbacks || []).map((model) => [model]), models),
    el("details", { open: Boolean(pool.hard_routes?.length || pool.mirror) }, text("summary", "More settings"),
      picker("Models for hard prompts", "hard", (pool.hard_routes || []).map((model) => [model]), models, "Long prompts, code and reasoning go to these, and the rest to the others. Leave empty to treat all prompts alike."),
      el("div", { className: "fields" }, field("Send a copy to", "mirror", { value: pool.mirror?.route || "", options: [["", "Nobody"], ...models.map((model) => [model, model])] }, "To compare a model in the logs. Clients never see its answers, and the keys pay for them"),
        field("Of how many requests, %", "percent", { type: "number", min: 1, max: 100, step: 1, value: pool.mirror?.percent || 10 }))),
  ], name ? "Save changes" : "Add group", async (fields) => {
    const routes = Object.fromEntries(picked("weight"));
    if (!Object.keys(routes).length) throw new Error("Add at least one model.");
    const title = name || fields.name.value.trim();
    await api(`pools/${path(title)}`, "PUT", { ...pool, routes, fallbacks: picked("fallback").map(([model]) => model), strategy: fields.strategy.value,
      session_affinity: fields.affinity.checked, hard_routes: picked("hard").map(([model]) => model), mirror: fields.mirror.value ? { route: fields.mirror.value, percent: Number(fields.percent.value) } : null });
    say(`Saved ${title}`);
  });
}

const claudeTools = (base, key) => `claude mcp add --transport http relayorb ${base}/mcp --header "Authorization: Bearer ${key}"`;
const SIGN_INS = { user: "Everyone with their own account", gateway: "The gateway with its own account", token: "Everyone with their own token" };
const toolStates = new Map(); // What each server last said, so that a redraw doesn't start empty.
function toolState(server) {
  const node = el("div");
  const draw = (state) => {
    if (!state) return node.replaceChildren(text("span", "Asking…", "muted"));
    if (state.state === "ready") {
      const tools = state.tools.filter((tool) => tool.offered).length;
      const more = [state.prompts && plural(state.prompts, "prompt"), state.resources && plural(state.resources, "resource")].filter(Boolean).join(", ");
      return node.replaceChildren(text("span", plural(tools, "tool"), "good"), more ? small(more) : "");
    }
    const waiting = state.state === "sign_in";
    return node.replaceChildren(text("span", waiting ? "Not signed in" : "Can't be used", waiting ? "warn" : "bad"),
      waiting ? "" : small(state.reason));
  };
  draw(toolStates.get(server.name));
  api(`mcp/${path(server.name)}`).then((state) => { toolStates.set(server.name, state); draw(state); })
    .catch((error) => draw({ state: "failed", reason: error.message }));
  return node;
}
async function toolsPage() {
  const { servers, address, can_sign_in: canSignIn } = await api("mcp");
  const base = address || location.origin;
  const actions = (server) => [
    (server.sign_in === "user" || server.takes_token) && canSignIn && !server.signed_in ? button(server.takes_token ? "Enter token" : "Sign in", () => signInTo("mcp", server.name), "plain") : null,
    button("Tools", () => toolList(server), "plain"),
    server.signed_in && server.takes_token ? button("Forget token", () => confirm(`Forget your token for ${server.name}?`, "Your keys can't use it until you enter one again.", "Forget token",
      async () => { await api(`mcp/${path(server.name)}/sign-in`, "DELETE"); toolStates.delete(server.name); say(`Forgot your token for ${server.name}`); }), "plain") : server.signed_in ? button("Sign out", () => confirm(`Sign out of ${server.name}?`, "Your keys can't use it until you sign in again.", "Sign out",
      async () => { await api(`mcp/${path(server.name)}/sign-in`, "DELETE"); toolStates.delete(server.name); say(`Signed out of ${server.name}`); }), "plain") : null,
    admin() && server.sign_in === "user" ? button("Register again", () => confirm(`Register again for ${server.name}?`, "For when its sign-in page says that it doesn't know RelayOrb. The next person who signs in registers it.", "Register again",
      async () => { await api(`mcp/${path(server.name)}/registration`, "DELETE"); say(`The next sign-in to ${server.name} registers RelayOrb again`); }), "plain") : null,
    admin() && server.managed ? [button("Edit", () => toolServerForm(server), "plain"),
      button("Remove", () => confirm(`Remove ${server.name}?`, "Its tools disappear for every client at once.", "Remove server",
        async () => { await api(`mcp/${path(server.name)}`, "DELETE"); toolStates.delete(server.name); say(`Removed ${server.name}`); }), "plain danger")] : null,
  ];
  return [
    top("MCP servers", servers.length ? button("Connect a client", () => toolClients(base)) : null, admin() ? button("Add server", () => toolServerForm(null), "primary") : null),
    el("section", { className: "panel" }, table([["Name"], ["Offers"], ["Sign-in"], ["Who can use it"], [""]], servers.map((server) => [
      [text("span", server.name, "name"), server.description ? small(server.description) : null, server.url || server.command ? small(server.url || `Runs ${server.command}`) : null],
      toolState(server),
      server.takes_token ? [SIGN_INS.token, server.signed_in ? el("small", { className: "good", textContent: "RelayOrb has yours" }) : null] : server.sign_in ? [SIGN_INS[server.sign_in], server.signed_in ? el("small", { className: "good", textContent: "You're signed in" }) : null] : "–",
      server.everyone ? "Every key" : "Keys that name it",
      [actions(server), admin() && !server.managed ? text("div", "In the config file", "hint") : null],
    ]), admin() ? "No MCP servers yet. Add one, and every client reaches its tools through RelayOrb, with your keys, limits and log."
      : "None of your keys can use an MCP server. Ask an admin for access."),
    servers.length ? text("p", `Clients use one address for all of them: ${base}/mcp. Each key sees only what it may use.`, "hint") : null),
  ];
}
function toolClients(base) {
  const box = dialog("Connect a client", text("p", "Put one of your RelayOrb keys where it says KEY. New servers and tools appear by themselves."),
    copyable("Claude Code", claudeTools(base, "KEY")),
    copyable("Codex", `export RELAYORB_KEY=KEY\ncodex mcp add relayorb --url ${base}/mcp --bearer-token-env-var RELAYORB_KEY`),
    copyable("Cursor, VS Code and others", JSON.stringify({ mcpServers: { relayorb: { type: "http", url: `${base}/mcp`, headers: { Authorization: "Bearer KEY" } } } }, null, 2)),
    text("p", `For a single server, use ${base}/mcp/NAME.`, "hint"),
    el("div", { className: "end" }, button("Done", () => box.close(), "primary")));
}
async function toolList(server) {
  const state = await api(`mcp/${path(server.name)}`).catch((error) => ({ tools: [], reason: error.message }));
  const about = (tool) => [tool.annotations?.readOnlyHint ? "Only reads" : tool.annotations?.destructiveHint ? "Can delete or overwrite" : null,
    tool.price_micros ? `${usd(tool.price_micros)} a call` : null, tool.offered ? null : "Hidden by the settings"].filter(Boolean).join(", ");
  const box = dialog(`Tools of ${server.name}`, state.reason ? text("p", state.reason, "problem") : null,
    el("ul", { className: "offered" }, state.tools.map((tool) => el("li", { className: tool.offered ? "" : "muted" },
      text("strong", tool.name), about(tool) ? small(about(tool)) : null, tool.description ? text("p", tool.description) : null))),
    state.tools.length || state.reason ? null : text("p", "It offers no tools.", "nothing"),
    el("div", { className: "end" }, button("Close", () => box.close(), "primary")));
}
async function signInTo(what, name) {
  // Opened at once, because browsers block windows that open later.
  const page = open_page();
  try {
    const { url } = await api(`${what}/${path(name)}/sign-in`, "POST");
    if (page) page.location = url; else location = url;
  } catch (error) { page?.close(); problem(error.message); }
}
const open_page = () => { const page = window.open("about:blank", "_blank"); if (page) page.opener = null; return page; };
function toolServerForm(server) {
  const now = server?.settings || {}, oauth = now.oauth || {}, token = now.user_token || {};
  const kinds = [["mcp", "An MCP server"], ["sse", "An MCP server with the older SSE transport"], ["openapi", "A REST API with an OpenAPI file"], ["search", "A web search service"]];
  const engines = { brave: "Brave Search", exa: "Exa", firecrawl: "Firecrawl", linkup: "Linkup", perplexity: "Perplexity", searxng: "SearXNG", serper: "Serper", tavily: "Tavily" };
  const kind = now.search ? "search" : now.openapi ? "openapi" : now.type === "sse" ? "sse" : "mcp";
  const file = el("div", { hidden: kind !== "openapi" },
    field("Address of the OpenAPI file", "openapi", { type: "url", required: kind === "openapi", value: now.openapi || "", placeholder: "https://example.com/openapi.json" }, "Each operation in it becomes a tool"));
  const engine = el("div", { hidden: kind !== "search" },
    field("Service", "search", { value: now.search || "tavily", options: Object.entries(engines) }, "Every model can then search the web. The key comes from the service’s usual variable, such as TAVILY_API_KEY, or from a header below. SearXNG needs its address"));
  const lines = (list) => (list || []).join(", ");
  const pasted = el("div", { className: "fields", hidden: !now.user_token },
    field("Header", "token_header", { value: token.header || "Authorization", autocomplete: "off" }),
    field("In front of the token", "token_prefix", { value: token.prefix ?? "Bearer ", autocomplete: "off" }, "Often “Bearer ” with a space, or nothing"),
    field("Where people get one", "token_help", { value: token.help || "", autocomplete: "off" }, "Shown where they enter it"));
  const own = el("div", { className: "fields", hidden: !now.oauth },
    field("Client ID", "client_id", { value: oauth.client_id || "", autocomplete: "off" }, "Leave empty if clients can register themselves"),
    field("Variable with the client secret", "client_secret_env", { value: oauth.client_secret_env || "", autocomplete: "off", placeholder: "RELAYORB_MCP_…" }),
    field("Scopes", "scopes", { value: (oauth.scopes || []).join(" "), autocomplete: "off" }));
  form(server ? `Edit ${server.name}` : "Add MCP server", [
    el("div", { className: "fields" },
      server ? null : field("Name", "name", { required: true, pattern: "[A-Za-z0-9][A-Za-z0-9_\\-]{0,39}", autocomplete: "off", title: "Letters, digits, dashes and underscores" }, "Its tools get this name in front"),
      field("Address", "url", { type: "url", required: kind !== "search", value: now.url || "", placeholder: "https://example.com/mcp" })),
    field("What is there", "kind", { value: kind, options: kinds, onchange: (event) => {
      const api = event.target.value === "openapi";
      file.hidden = !api;
      $("input", file).required = api;
      const searches = event.target.value === "search";
      engine.hidden = !searches;
      event.target.form.elements.url.required = !searches;
    } }), file, engine,
    field("What it's for", "description", { value: now.description || "", autocomplete: "off" }, "Models read this, too"),
    field("Sign-in", "sign_in", { value: now.user_token ? "token" : oauth.sign_in || "", options: [["", "None, or a key in a header"], ...Object.entries(SIGN_INS)],
      onchange: (event) => { own.hidden = !["user", "gateway"].includes(event.target.value); pasted.hidden = event.target.value !== "token"; } }), own, pasted,
    el("div", { className: "fields one" }, field("Headers", "headers", { rows: 2, value: headerLines(now.headers), placeholder: "Authorization: Bearer TOKEN", spellcheck: false },
      "For a key that everyone shares. One on each line. Nobody can read a value here again after you save it. ${RELAYORB_MCP_NAME} takes it from a variable instead.")),
    check("Every key can use it", "everyone", now.everyone),
    el("details", { open: Boolean(server) }, text("summary", "More settings"), el("div", { className: "fields" },
        field("Only these tools", "allowed_tools", { value: lines(now.allowed_tools), placeholder: "All", autocomplete: "off" }),
        field("Never these tools", "blocked_tools", { value: lines(now.blocked_tools), placeholder: "None", autocomplete: "off" }),
        field("Price of a call, in dollars", "price", { type: "number", min: 0, step: "any", value: dollars(now.call_price_micros) }, "Counts toward budgets"))),
  ], server ? "Save changes" : "Add server", async (fields) => {
    const name = server?.name || fields.name.value.trim();
    const headers = readHeaders(fields.headers);
    const settings = { ...now, url: fields.url.value.trim() || null, description: fields.description.value.trim() || null, headers, search: fields.kind.value === "search" ? fields.search.value : null, everyone: fields.everyone.checked,
      allowed_tools: words(fields.allowed_tools), blocked_tools: words(fields.blocked_tools), call_price_micros: micros(fields.price),
      openapi: fields.kind.value === "openapi" ? fields.openapi.value.trim() : null, type: fields.kind.value === "sse" ? "sse" : null,
      user_token: fields.sign_in.value === "token" ? { header: fields.token_header.value.trim(), prefix: fields.token_prefix.value, help: fields.token_help.value.trim() || null } : null,
      oauth: ["user", "gateway"].includes(fields.sign_in.value) ? { ...oauth, sign_in: fields.sign_in.value, client_id: fields.client_id.value.trim() || null,
        client_secret_env: fields.client_secret_env.value.trim() || null, scopes: words(fields.scopes) } : null };
    await api(`mcp/${path(name)}`, "PUT", settings);
    toolStates.delete(name);
    say(`Saved ${name}`);
  });
}

// ---------------------------------------------------------------- agents

const agentList = async () => (await api("agents")).agents;
// Which agents a key, team or user may use. `null` leaves it to the others.
function agentFields(allowed, agents, inherit) {
  if (!agents.length && !allowed) return null;
  const now = !allowed ? "inherit" : !allowed.length ? "none" : allowed.includes("*") ? "all" : "some";
  const names = [...new Set([...agents.map((agent) => agent.name), ...(now === "some" ? allowed : [])])];
  const list = el("div", { className: "checks", hidden: now !== "some" }, names.map((name) =>
    el("label", {}, el("input", { type: "checkbox", name: "agent", value: name, checked: now === "some" && allowed.includes(name) }), name)));
  const choice = (value, label) => el("label", {},
    el("input", { type: "radio", name: "agents", value, checked: now === value, onchange: () => { list.hidden = value !== "some"; } }), label);
  return el("fieldset", {}, text("legend", "Agents"), el("div", { className: "checks" },
    choice("inherit", inherit), choice("all", "All agents, also new ones"), choice("some", "Only these"), choice("none", "None at all")), list);
}
function readAgents(fields, before) {
  if (!fields.agents) return before ?? null;
  if (fields.agents.value === "inherit") return null;
  if (fields.agents.value === "none") return [];
  if (fields.agents.value === "all") return ["*"];
  const chosen = [...document.querySelectorAll("dialog [name=agent]:checked")].map((box) => box.value);
  if (!chosen.length) throw new Error("Choose at least one agent, or none at all.");
  return chosen;
}
const agentStates = new Map(); // What each agent last said, so that a redraw doesn't start empty.
function agentState(agent) {
  const node = el("div");
  const draw = (state) => {
    if (!state) return node.replaceChildren(text("span", "Asking…", "muted"));
    if (state.state === "ready") return node.replaceChildren(text("span", "Ready", "good"), small(`A2A ${state.protocol}${state.skills?.length ? `, ${plural(state.skills.length, "skill")}` : ""}`));
    const waiting = state.state === "sign_in";
    return node.replaceChildren(text("span", waiting ? "Not signed in" : "Can't be used", waiting ? "warn" : "bad"), waiting ? "" : small(state.reason));
  };
  draw(agentStates.get(agent.name));
  api(`agents/${path(agent.name)}`).then((state) => { agentStates.set(agent.name, state); draw(state); })
    .catch((error) => draw({ state: "failed", reason: error.message }));
  return node;
}
const agentPrice = (agent) => [agent.call_price_micros ? `${usd(agent.call_price_micros)} a message` : null,
  agent.token_prices ? `${usd(agent.token_prices.input_micros_per_million)} in and ${usd(agent.token_prices.output_micros_per_million)} out for a million tokens` : null,
  agent.max_cost_micros ? `At most ${usd(agent.max_cost_micros)} with all it leads to` : null].filter(Boolean);
const chainView = { offset: 0 };
async function agentsPage() {
  const [{ agents, address, can_sign_in: canSignIn, handling }, { chains }] = await Promise.all([api("agents"), api(`chains?limit=11&offset=${chainView.offset}`)]);
  const base = address || location.origin;
  const forget = (agent, title, why, label, done) => confirm(title, why, label, async () => { await api(`agents/${path(agent.name)}/sign-in`, "DELETE"); agentStates.delete(agent.name); say(done); });
  const actions = (agent) => [
    (agent.sign_in === "user" || agent.takes_token) && canSignIn && !agent.signed_in ? button(agent.takes_token ? "Enter token" : "Sign in", () => signInTo("agents", agent.name), "plain") : null,
    button("Requests", () => showRequests({ kind: "agents", model: agent.name }), "plain"),
    button("Card", () => agentCard(agent, base), "plain"),
    button("Connect", () => agentConnect(agent, base), "plain"),
    agent.signed_in && agent.takes_token ? button("Forget token", () => forget(agent, `Forget your token for ${agent.name}?`, "Your keys can't use it until you enter one again.", "Forget token", `Forgot your token for ${agent.name}`), "plain")
      : agent.signed_in ? button("Sign out", () => forget(agent, `Sign out of ${agent.name}?`, "Your keys can't use it until you sign in again.", "Sign out", `Signed out of ${agent.name}`), "plain") : null,
    admin() && agent.sign_in === "user" ? button("Register again", () => confirm(`Register again for ${agent.name}?`, "For when its sign-in page says that it doesn't know RelayOrb. The next person who signs in registers it.", "Register again",
      async () => { await api(`agents/${path(agent.name)}/registration`, "DELETE"); say(`The next sign-in to ${agent.name} registers RelayOrb again`); }), "plain") : null,
    admin() && !agent.blocked ? button("Block", () => confirm(`Block ${agent.name}?`, "Every message to it is refused at once, whoever sends it. What it's working on now can still finish, but it can't use models or tools for that any more.", "Block agent",
      async () => { await api(`agents/${path(agent.name)}/block`, "PUT"); say(`Blocked ${agent.name}`); }), "plain") : null,
    admin() && agent.blocked_here ? button("Allow again", async () => {
      try { await api(`agents/${path(agent.name)}/block`, "DELETE"); say(`${agent.name} works again`); show(); } catch (error) { problem(error.message); }
    }, "plain") : null,
    admin() && agent.managed ? [button("Edit", () => agentForm(agent), "plain"),
      button("Remove", () => confirm(`Remove ${agent.name}?`, "Messages to it are refused from now on. What it cost stays in the records.", "Remove agent",
        async () => { await api(`agents/${path(agent.name)}`, "DELETE"); agentStates.delete(agent.name); say(`Removed ${agent.name}`); }), "plain danger")] : null,
  ];
  const uses = (agent) => [["Models", agent.models], ["MCP", agent.mcp], ["Agents", agent.agents]].filter(([, list]) => list.length).map(([what, list]) => text("div", `${what}: ${list.join(", ")}`));
  return [
    top("Agents", admin() ? button("Add agent", () => agentForm(null), "primary") : null),
    el("section", { className: "panel" }, table([["Name"], ["State"], ["Can use for its caller"], ["Price"], ["Who can use it"], [""]], agents.map((agent) => [
      [text("span", agent.name, "name"), agent.url ? small(agent.url) : null],
      agent.blocked ? text("span", "Blocked", "bad") : agentState(agent),
      uses(agent).length ? uses(agent) : "Nothing",
      agentPrice(agent).length ? agentPrice(agent).map((line) => text("div", line)) : "–",
      agent.everyone ? "Every key" : "Keys that name it",
      [actions(agent), admin() && !agent.managed ? text("div", "In the config file", "hint") : null],
    ]), admin() ? "No agents yet. Add one that speaks A2A, and everyone reaches it through RelayOrb, with your keys, budgets and log."
      : "None of your keys can use an agent. Ask an admin for access."),
    agents.length ? text("p", `Each agent is at ${base}/a2a/NAME. What it does for a caller counts toward that caller's budget. A chain of calls can be ${plural(handling.max_depth, "agent")} deep and make ${count(handling.max_calls)} calls.`, "hint") : null),
    chains.length || chainView.offset ? el("section", { className: "panel" }, text("h2", "Latest chains"), text("p", "What each first call led to, with all the models, tools and agents behind it.", "hint"),
      table([["Time"], ["Key"], ["First agent"], ["Requests", "num"], ["Cost", "num"], [""]], chains.slice(0, 10).map((it) => [when(it.started_ms), it.app, it.agent || "–",
        count(it.requests), [usd(it.cost_micros), it.held_micros ? small(`${usd(it.held_micros)} held`) : null], button("Show", () => chainDetails(it.chain), "plain")]), "No more chains."),
      el("div", { className: "actions" }, chainView.offset ? button("Newer", () => { chainView.offset -= 10; show(); }) : null,
        chains.length > 10 ? button("Older", () => { chainView.offset += 10; show(); }) : null)) : null,
  ];
}
async function agentCard(agent, base) {
  const state = await api(`agents/${path(agent.name)}`).catch((error) => ({ skills: [], reason: error.message }));
  const facts = [["Says it is", state.title], ["Version", state.version], ["By", state.provider], ["Speaks", state.protocol && `A2A ${state.protocol} over ${state.binding}`], ["Clients use", `${base}/a2a/${agent.name}`]].filter(([, value]) => value);
  const box = dialog(agent.name, state.reason ? text("p", state.reason, "problem") : null, state.description ? text("p", state.description) : null,
    el("dl", {}, facts.map(([name, value]) => [text("dt", name), text("dd", String(value))])),
    state.skills?.length ? el("ul", { className: "offered" }, state.skills.map((skill) => el("li", {}, text("strong", skill.name || skill.id), skill.description ? text("p", skill.description) : null))) : null,
    el("div", { className: "end" }, button("Close", () => box.close(), "primary")));
}
function agentConnect(agent, base) {
  const url = `${base}/a2a/${agent.name}`;
  const box = dialog(`Connect to ${agent.name}`, text("p", "Any A2A client works with this address. Put one of your RelayOrb keys where it says KEY."),
    copyable("Address", url),
    copyable("curl", `curl ${url} -H "Authorization: Bearer KEY" -H "A2A-Version: 1.0" -H "Content-Type: application/json" \\\n  -d '{"jsonrpc":"2.0","id":1,"method":"SendMessage","params":{"message":{"messageId":"1","role":"ROLE_USER","parts":[{"text":"Hello"}]}}}'`),
    copyable("OpenAI SDKs and chat apps", `Base URL: ${base}/v1\nModel:    a2a/${agent.name}`),
    el("div", { className: "end" }, button("Done", () => box.close(), "primary")));
}
async function agentForm(agent) {
  const [servers, agents, rails] = await Promise.all([mcpServers(), agentList(), allRails()]);
  const now = agent?.settings || {}, oauth = now.oauth || {}, token = now.user_token || {}, prices = now.token_prices || {}, limits = now.limits || {};
  const pasted = el("div", { className: "fields", hidden: !now.user_token },
    field("Header", "token_header", { value: token.header || "Authorization", autocomplete: "off" }),
    field("In front of the token", "token_prefix", { value: token.prefix ?? "Bearer ", autocomplete: "off" }, "Often “Bearer ” with a space, or nothing"),
    field("Where people get one", "token_help", { value: token.help || "", autocomplete: "off" }, "Shown where they enter it"));
  const own = el("div", { className: "fields", hidden: !now.oauth },
    field("Client ID", "client_id", { value: oauth.client_id || "", autocomplete: "off" }, "Leave empty if clients can register themselves"),
    field("Variable with the client secret", "client_secret_env", { value: oauth.client_secret_env || "", autocomplete: "off", placeholder: "RELAYORB_AGENT_…" }),
    field("Scopes", "scopes", { value: (oauth.scopes || []).join(" "), autocomplete: "off" }));
  const money = { type: "number", min: 0, step: "any", inputMode: "decimal" };
  const suggest = (label, name, value, names, hint) => {
    const known = el("datalist", { id: `${name}-names` }, ["*", ...names].map((value) => el("option", { value })));
    const entry = field(label, name, { value: (value || []).join(", "), autocomplete: "off", placeholder: "None" }, hint);
    $("input", entry).setAttribute("list", known.id);
    return [entry, known];
  };
  form(agent ? `Edit ${agent.name}` : "Add agent", [
    el("div", { className: "fields" },
      agent ? null : field("Name", "name", { required: true, pattern: "[A-Za-z0-9][A-Za-z0-9_\\-]{0,39}", autocomplete: "off", title: "Letters, digits, dashes and underscores" }, "Clients find it at /a2a/NAME"),
      field("Address", "url", { type: "url", required: true, value: now.url || "", placeholder: "https://agent.example.com" }, "RelayOrb reads its agent card there")),
    el("fieldset", {}, text("legend", "What it can use for its caller"), text("p", "The agent gets a pass with each message. What it does with that counts toward the budget of whoever sent the message, and the agent needs no key of its own. Separate names with commas; a * stands for any text.", "hint"),
      el("div", { className: "fields" }, suggest("Models", "may_models", now.models, limitable()), suggest("MCP servers", "may_mcp", now.mcp, servers.map((server) => server.name), "Or single tools, as SERVER/TOOL"),
        suggest("Other agents", "may_agents", now.agents, agents.map((other) => other.name).filter((name) => name !== agent?.name)))),
    el("fieldset", {}, text("legend", "What a message costs"), el("div", { className: "fields" },
      field("Dollars a message", "price", { ...money, placeholder: "Nothing", value: dollars(now.call_price_micros) }, "Counts toward budgets"),
      field("At most in all", "most", { ...money, placeholder: "The caller's budget", value: dollars(now.max_cost_micros) }, "Models, tools and other agents included"),
      field("Calls it can lead to", "most_calls", { type: "number", min: 1, max: 100000, placeholder: "As in the config", value: now.max_calls ?? "" }, "Stops loops"))),
    field("Sign-in", "sign_in", { value: now.user_token ? "token" : oauth.sign_in || "", options: [["", "None, or a key in a header"], ...Object.entries(SIGN_INS)],
      onchange: (event) => { own.hidden = !["user", "gateway"].includes(event.target.value); pasted.hidden = event.target.value !== "token"; } }), own, pasted,
    el("div", { className: "fields one" }, field("Headers", "headers", { rows: 2, value: headerLines(now.headers), placeholder: "Authorization: Bearer TOKEN", spellcheck: false },
      "For a key that everyone shares. One on each line. Nobody can read a value here again after you save it. ${RELAYORB_AGENT_NAME} takes it from a variable instead.")),
    check("It can use only what its caller may use too", "callers_access", now.callers_access),
    check("Every key can use it", "everyone", now.everyone), check("Anyone can read its card, without a key", "public_card", now.public_card),
    railFields(now.guardrails, rails, "For its messages, besides those that check every request"),
    el("details", {}, text("summary", "More settings"), el("div", { className: "fields" },
      field("Dollars each day", "daily", { ...money, placeholder: "No limit", value: dollars(limits.daily_budget_micros) }, "For all keys together"),
      field("Dollars each month", "monthly", { ...money, placeholder: "No limit", value: dollars(limits.monthly_budget_micros) }),
      field("Messages a minute", "rpm", { type: "number", min: 1, placeholder: "No limit", value: limits.requests_per_minute ?? "" }),
      field("Messages at once", "parallel", { type: "number", min: 1, placeholder: "No limit", value: limits.parallel_requests ?? "" }),
      field("Dollars for a million tokens in", "price_in", { ...money, placeholder: "Nothing", value: dollars(prices.input_micros_per_million) }, "Agents don't report tokens, so RelayOrb counts four characters as one"),
      field("Dollars for a million tokens out", "price_out", { ...money, placeholder: "Nothing", value: dollars(prices.output_micros_per_million) }),
      field("Tokens an answer is charged for, at most", "tokens_out", { type: "number", min: 1, value: prices.max_output_tokens ?? 8192 }),
      field("Silence before it's given up, seconds", "timeout", { type: "number", min: 1, max: 3600, placeholder: "600", value: now.timeout_seconds ?? "" }),
      field("Address of its card", "card_url", { type: "url", placeholder: "At the usual place", value: now.card_url || "" }),
      field("Headers that clients can set", "forward_headers", { value: (now.forward_headers || []).join(", "), autocomplete: "off", placeholder: "None" }, `They can also send them as x-a2a-${agent?.name || "NAME"}-HEADER`),
      field("Other names", "aliases", { value: (now.aliases || []).join(", "), autocomplete: "off", placeholder: "None" }, "Clients find it under these too"))),
  ], agent ? "Save changes" : "Add agent", async (fields) => {
    const name = agent?.name || fields.name.value.trim();
    const price_in = micros(fields.price_in) || 0, price_out = micros(fields.price_out) || 0;
    const settings = { ...now, url: fields.url.value.trim(), headers: readHeaders(fields.headers), everyone: fields.everyone.checked, public_card: fields.public_card.checked, callers_access: fields.callers_access.checked,
      models: commas(fields.may_models), mcp: commas(fields.may_mcp), agents: commas(fields.may_agents), guardrails: readRails(),
      call_price_micros: micros(fields.price), max_cost_micros: micros(fields.most), max_calls: whole(fields.most_calls),
      limits: { ...limits, daily_budget_micros: micros(fields.daily), monthly_budget_micros: micros(fields.monthly), requests_per_minute: whole(fields.rpm), parallel_requests: whole(fields.parallel) },
      token_prices: price_in || price_out ? { input_micros_per_million: price_in, output_micros_per_million: price_out, max_output_tokens: whole(fields.tokens_out) } : null,
      timeout_seconds: whole(fields.timeout), card_url: fields.card_url.value.trim() || null, forward_headers: words(fields.forward_headers), aliases: commas(fields.aliases),
      user_token: fields.sign_in.value === "token" ? { header: fields.token_header.value.trim(), prefix: fields.token_prefix.value, help: fields.token_help.value.trim() || null } : null,
      oauth: ["user", "gateway"].includes(fields.sign_in.value) ? { ...oauth, sign_in: fields.sign_in.value, client_id: fields.client_id.value.trim() || null,
        client_secret_env: fields.client_secret_env.value.trim() || null, scopes: words(fields.scopes) } : null };
    await api(`agents/${path(name)}`, "PUT", settings);
    agentStates.delete(name);
    say(`Saved ${name}`);
  });
}
// Everything that a first call led to, each step below the one that made it.
async function chainDetails(id) {
  try {
    const chain = await api(`chains/${path(id)}`);
    const name = (step) => (step.provider === "a2a" ? step.model : step.provider === "mcp" ? step.model : step.route || step.model || "–");
    const kind = (step) => (step.provider === "a2a" ? "Agent" : step.provider === "mcp" ? "Tool" : "Model");
    const facts = [["Key", chain.app], ["Began", when(chain.started_ms)], ["Cost", usd(chain.cost_micros)], ["Held", chain.held_micros ? usd(chain.held_micros) : null], ["Requests", count(chain.requests)], ["Trace ID", chain.trace_id]].filter(([, value]) => value);
    const box = dialog("Chain of calls", el("dl", {}, facts.map(([name, value]) => [text("dt", name), text("dd", String(value))])),
      table([["Step"], ["Result"], ["Time", "num"], ["Cost", "num"], ["With all below", "num"], [""]], chain.steps.map((step) => {
        const label = el("div", { className: "step" }, text("span", name(step), "name"), small(kind(step)));
        label.style.setProperty("--depth", Math.min(step.depth, 8));
        return [label, outcome(isStopped(step) ? "guardrail_blocked" : step.outcome), took(step), step.cost_micros !== null ? usd(step.cost_micros) : step.reserved_micros !== null ? `${usd(step.reserved_micros)} held` : "–",
          chain.steps.some((other) => other.parent === step.id) ? usd(step.total_micros) : "", button("Details", () => { box.close(); requestDetails(step); }, "plain")];
      })),
      chain.more ? text("p", `These are the first ${count(chain.steps.length)} steps.`, "hint") : null,
      el("div", { className: "end" }, button("Close", () => box.close(), "primary")));
  } catch (error) { problem(error.message); }
}

// ---------------------------------------------------------------- guardrails

const RAILS = {
  personal_data: ["Personal data", "Finds email addresses, phone and card numbers, bank accounts and national IDs"],
  secrets: ["Secrets", "Finds API keys, tokens, passwords in addresses and private keys"],
  prompt_attacks: ["Prompt attacks", "Finds texts that try to override the model's instructions, also in what tools return"],
  words: ["Words and patterns", "Finds words of your choice, and regular expressions"],
  tools: ["Tool rules", "Decides which tools models may call, and with what"],
  service: ["Your own service", "Asks a program of yours, which can allow, change or block"],
  presidio: ["Presidio", "Also finds names and places, with a Presidio server that you run"],
  bedrock: ["Amazon Bedrock Guardrails", "Asks a guardrail that you made in Bedrock, whichever provider the model is from"],
  lakera: ["Lakera Guard", "Asks Lakera, which finds prompt attacks, personal data and harmful content"],
  azure_content_safety: ["Azure AI Content Safety", "Rates hate, violence, sexual content and self-harm, and finds prompt attacks"],
  model_armor: ["Google Model Armor", "Asks a template that you made in Google Cloud, whichever provider the model is from"],
  moderation: ["OpenAI moderation", "Finds hate, violence, sexual content and self-harm"],
};
const PLACES = { prompts: "Prompts", tool_results: "Tool results", answers: "Answers", tool_calls: "Tool calls" };
const DOES = { block: "Blocks", mask: "Hides", log: "Only notes" };
const listed = (names) => new Intl.ListFormat("en", { type: "conjunction" }).format(names);
async function railsPage() {
  const { guardrails: rails, kinds } = await api("guardrails");
  const did = (rail) => {
    const recent = Object.entries(rail.recent || {});
    return recent.length ? recent.map(([action, times]) => text("div", `${count(times)} ${action}`)) : "–";
  };
  return [
    top("Guardrails", rails.length ? button("Try a text", () => railTry()) : null, admin() ? button("Add guardrail", () => railForm(null, kinds), "primary") : null),
    el("section", { className: "panel" }, table([["Name"], ["What it does"], ["Reads"], ["Checks"], ...(seesAll() ? [["Requests in 7 days"]] : []), [""]], rails.map((rail) => [
      [text("span", rail.name, "name"), rail.description ? small(rail.description) : null, rail.problem ? el("small", { className: "bad", textContent: `Can't work, so requests are refused: ${rail.problem}` }) : null],
      rail.type ? [RAILS[rail.type][0], small(DOES[rail.action])] : "–",
      rail.check ? titled(listed(rail.check.map((place) => PLACES[place].toLowerCase()))) : "–",
      rail.optional ? "Those that name it" : rail.except?.length ? ["Every request", small(`except ${listed(rail.except.map((one) => one.replace(":", " ")))}`)] : "Every request",
      ...(seesAll() ? [did(rail)] : []),
      [button("Try", () => railTry(rail.name), "plain"),
        admin() && rail.managed ? [rail.settings ? button("Edit", () => railForm(rail, kinds), "plain") : null,
          button("Remove", () => confirm(`Remove ${rail.name}?`, "Requests are no longer checked by it from now on.", "Remove guardrail",
            async () => { await api(`guardrails/${path(rail.name)}`, "DELETE"); say(`Removed ${rail.name}`); }), "plain danger")] : null,
        admin() && !rail.managed ? text("div", "In the config file", "hint") : null],
    ]), admin() ? "No guardrails yet. Add one to hide personal data and secrets from models, or to block prompt attacks." : "This gateway has no guardrails."),
    rails.length ? text("p", "What is hidden in a prompt comes back in the answer, so people see their own data and the model doesn't.", "hint") : null),
  ];
}
// Shows a text as the guardrails leave it, while someone types.
function railTrial(settings, name) {
  const place = field("It is", "try_place", { options: [["prompts", "A prompt"], ["tool_results", "What a tool returned"], ["answers", "An answer"], ["tool_calls", "A tool call"]], value: "prompts" });
  const input = field("Text", "try_text", { rows: 4, spellcheck: false, placeholder: "I'm Jane, jane@example.com. My card is 4242 4242 4242 4242." });
  const result = el("output", { className: "trial", hidden: true });
  let turn = 0, waiting = 0;
  const run = async () => {
    const mine = ++turn, value = $("textarea", input).value;
    if (!value.trim()) { result.hidden = true; return; }
    let shown;
    try {
      const tried = await api("guardrails/try", "POST", { text: value, place: $("select", place).value, ...(name ? { name: typeof name === "function" ? name() : name } : {}), ...(settings ? { settings: settings() } : {}) });
      const found = tried.found.map(railNote);
      shown = [tried.blocked ? text("strong", tried.blocked, "bad") : text("pre", tried.text), text("p", found.length ? found.join("; ") : "Nothing found.", "hint")];
    } catch (error) { shown = [text("span", error.message, "bad")]; }
    if (mine === turn) { result.replaceChildren(...shown); result.hidden = false; }
  };
  const later = () => { clearTimeout(waiting); waiting = setTimeout(run, 250); };
  input.addEventListener("input", later);
  place.addEventListener("change", run);
  return { node: el("div", { className: "tryout" }, place, input, result), again: later };
}
function railTry(name) {
  const box = dialog(name ? `Try ${name}` : "Try the guardrails", text("p", name ? "Shows what it does to a text." : "Shows what the guardrails for every request do to a text.", ""),
    text("p", "Nothing goes to a model, and nothing is kept.", "hint"), railTrial(null, name).node,
    el("div", { className: "end" }, button("Done", () => box.close(), "primary")));
}
function railForm(rail, kinds) {
  const now = rail?.settings || {};
  const type = field("What it does", "type", { options: Object.entries(RAILS).map(([value, [label]]) => [value, label]), value: now.type || "personal_data", disabled: Boolean(rail), onchange: () => redraw(true) });
  const about = el("p", { className: "hint" }), own = el("div", { className: "stack" });
  const pairs = (value) => Object.entries(value || {});
  const lines = (input) => input.value.split("\n").map((line) => line.trim()).filter(Boolean);
  const named = (input, sign, example) => Object.fromEntries(lines(input).map((line) => {
    const at = line.indexOf(sign);
    if (at < 1) throw new Error(`Write each line as ${example}.`);
    return [line.slice(0, at).trim(), line.slice(at + 1).trim()];
  }));
  const defaults = { personal_data: ["prompts", "tool_results"], secrets: ["prompts", "tool_results"], prompt_attacks: ["prompts", "tool_results"], presidio: ["prompts", "tool_results"], moderation: ["prompts", "answers"], tools: ["tool_calls"], lakera: ["prompts", "tool_results", "answers"], azure_content_safety: ["prompts", "tool_results", "answers"], model_armor: ["prompts", "tool_results", "answers"] };
  const HARMS = { Hate: "Hate", SelfHarm: "Self-harm", Sexual: "Sexual content", Violence: "Violence" };
  const KEYS = { lakera: "LAKERA_API_KEY", azure_content_safety: "CONTENT_SAFETY_KEY" };
  const redraw = (fresh) => {
    const kind = $("select", type).value, was = fresh ? {} : now, masks = ["personal_data", "secrets", "words", "presidio", "lakera", "model_armor"].includes(kind), asks = ["service", "presidio", "moderation", "bedrock", "lakera", "azure_content_safety", "model_armor"].includes(kind);
    const reads = was.check?.length ? was.check : defaults[kind] || Object.keys(PLACES);
    about.textContent = RAILS[kind][1] + ".";
    own.replaceChildren(...[
      kind === "bedrock" && el("div", { className: "fields" },
        field("Guardrail ID", "guardrail_id", { value: was.guardrail_id || "", required: true, autocomplete: "off", placeholder: "ff6ujrregl1q" }),
        field("Version", "version", { value: was.version || "", autocomplete: "off", placeholder: "DRAFT" }),
        field("Region", "region", { value: was.region || "", required: true, autocomplete: "off", placeholder: "us-east-1" })),
      kind === "model_armor" && el("div", { className: "fields" },
        field("Project", "project", { value: was.project || "", required: true, autocomplete: "off", placeholder: "my-project" }),
        field("Region", "region", { value: was.region || "", required: true, autocomplete: "off", placeholder: "us-central1" }),
        field("Template ID", "guardrail_id", { value: was.guardrail_id || "", required: true, autocomplete: "off" })),
      asks && !["bedrock", "model_armor"].includes(kind) && field("Address", "url", { type: "url", required: !["moderation", "lakera"].includes(kind), value: was.url || "", placeholder: { presidio: "http://localhost:5002", moderation: "OpenAI's own", lakera: "https://api.lakera.ai", azure_content_safety: "https://my-resource.cognitiveservices.azure.com" }[kind] || "https://example.com/check" }),
      kind === "lakera" && field("Project ID", "project", { value: was.project || "", autocomplete: "off", placeholder: "Lakera's default" }, "The project in Lakera whose policy decides"),
      kind === "azure_content_safety" && el("div", { className: "fields" },
        field("Looks for", "looks", { options: [["", "Harm and attacks"], ["harm", "Harmful content"], ["prompt_attacks", "Prompt attacks"]], value: was.only?.length === 1 ? was.only[0] : "" }),
        pairs(HARMS).map(([name, label]) => field(label, "harm", { "data-harm": name, options: [["2", "From low"], ["4", "From medium"], ["6", "Only high"], ["", "Ignore"],
          ...(![undefined, 2, 4, 6].includes(was.thresholds?.[name]) ? [[String(was.thresholds[name]), `From ${was.thresholds[name]}`]] : [])], value: pairs(was.thresholds).length ? String(was.thresholds[name] ?? "") : "4" }))),
      kind === "words" && field("Words", "words", { rows: 3, value: (was.words || []).join("\n"), spellcheck: false }, "One word or phrase on each line. Capitals don't matter."),
      kind === "words" && field("Patterns", "patterns", { rows: 2, value: pairs(was.patterns).map(([name, regex]) => `${name}: ${regex}`).join("\n"), spellcheck: false, placeholder: "employee_id: EMP-[0-9]{6}" }, "One regular expression on each line, with a name"),
      kind === "tools" && field("Never these tools", "blocked_tools", { value: (was.blocked_tools || []).join(", "), autocomplete: "off", placeholder: "delete_*, github/*" }, "A * stands for any text"),
      kind === "tools" && field("Only these tools", "allowed_tools", { value: (was.allowed_tools || []).join(", "), autocomplete: "off", placeholder: "All" }),
      kind === "tools" && field("Arguments", "arguments", { rows: 2, spellcheck: false, value: pairs(was.arguments).flatMap(([tool, rules]) => pairs(rules).map(([argument, regex]) => `${tool} ${argument}: ${regex}`)).join("\n"), placeholder: "send_email to: .*@example\\.com" }, "One rule on each line: the tool, its argument, and a regular expression that must fit"),
      el("div", { className: "fields" },
        field("When it finds something", "action", { options: [...(masks ? [["mask", kind === "model_armor" ? "Do what the template says" : "Hide it"]] : []), ["block", "Block the request"], ["log", "Only note it"]], value: was.action || (masks && !["words", "lakera"].includes(kind) ? "mask" : "block") }),
        kind === "prompt_attacks" && field("Sensitivity", "sensitivity", { options: [["low", "Low: fewest false alarms"], ["normal", "Normal"], ["high", "High: catches more, with more false alarms"]], value: was.sensitivity || "normal" }),
        asks && field("If it can't be reached", "if_down", { options: [["block", "Refuse requests"], ["allow", "Let them through unchecked"]], value: was.if_down || "block" })),
      kinds[kind] && el("details", { open: Boolean(was.only?.length || pairs(was.actions).length) }, text("summary", "Choose what it looks for"),
        el("div", { className: "kinds" }, kinds[kind].map((name) => {
          const wanted = was.actions?.[name] || (was.only?.length ? (was.only.includes(name) ? "" : "off") : ["ip_address", "mac_address"].includes(name) ? "off" : "");
          return field(titled(kindName(name)), "kind", { options: [["", "As above"], ["mask", "Hide"], ["block", "Block"], ["log", "Note"], ["off", "Ignore"]], value: wanted, "data-kind": name });
        }))),
      asks && el("details", { open: Boolean(was.key_env) }, text("summary", "Key and time limit"), el("div", { className: "fields" },
        field("Variable with its key", "key_env", { value: was.key_env || "", autocomplete: "off", placeholder: KEYS[kind] || "RELAYORB_GUARDRAIL_KEY" }, `Set where the gateway runs. The name starts with RELAYORB_GUARDRAIL_.${kind === "bedrock" ? " Without one, the gateway's AWS keys sign." : kind === "model_armor" ? " Without one, the gateway's Google account signs in." : KEYS[kind] ? ` Without one, it is ${KEYS[kind]}.` : ""}`),
        field("Seconds to wait", "timeout", { type: "number", min: 1, max: 60, value: was.timeout_seconds || "", placeholder: "10" }))),
      kind !== "tools" && el("fieldset", {}, text("legend", "What it reads"), el("div", { className: "checks" }, pairs(PLACES).filter(([place]) => kind !== "prompt_attacks" || defaults[kind].includes(place)).map(([place, label]) =>
        el("label", {}, el("input", { type: "checkbox", name: "check", value: place, checked: reads.includes(place) }), label)))),
    ].filter(Boolean));
    trial?.again();
  };
  const read = () => {
    const fields = node.elements, kind = fields.type.value, get = (name) => fields[name]?.value.trim();
    const settings = { ...(rail ? now : {}), type: kind, description: get("description") || null, optional: fields.who.value === "some", except: fields.who.value === "some" ? [] : get("except").split(",").map((one) => one.trim()).filter(Boolean), action: fields.action.value };
    for (const name of ["only", "actions"]) delete settings[name];
    const check = [...node.querySelectorAll("[name=check]:checked")].map((box) => box.value);
    if (kind !== "tools") {
      if (!check.length) throw new Error("Choose at least one thing that it reads.");
      settings.check = check;
    }
    const chosen = Object.fromEntries([...node.querySelectorAll("[data-kind]")].filter((input) => input.value && !(input.value === "off" && ["ip_address", "mac_address"].includes(input.dataset.kind))).map((input) => [input.dataset.kind, input.value]));
    for (const input of node.querySelectorAll("[data-kind]")) if (!input.value && ["ip_address", "mac_address"].includes(input.dataset.kind)) chosen[input.dataset.kind] = settings.action;
    if (Object.keys(chosen).length) settings.actions = chosen;
    if (kind === "words") Object.assign(settings, { words: lines(fields.words), patterns: named(fields.patterns, ":", "name: expression") });
    if (kind === "tools") {
      const list = (name) => get(name).split(/[\s,]+/).filter(Boolean);
      settings.blocked_tools = list("blocked_tools");
      settings.allowed_tools = list("allowed_tools").length ? list("allowed_tools") : null;
      settings.arguments = {};
      for (const [rule, regex] of Object.entries(named(fields.arguments, ":", "tool argument: expression"))) {
        const [tool, argument] = rule.split(/\s+/);
        if (!argument) throw new Error("Write each rule as tool argument: expression.");
        (settings.arguments[tool] ||= {})[argument] = regex;
      }
    }
    if (kind === "bedrock") Object.assign(settings, { guardrail_id: get("guardrail_id"), version: get("version") || null, region: get("region") });
    if (kind === "model_armor") Object.assign(settings, { project: get("project"), region: get("region"), guardrail_id: get("guardrail_id") });
    if (kind === "lakera") settings.project = get("project") || null;
    if (kind === "azure_content_safety") {
      const harms = [...node.querySelectorAll("[data-harm]")].map((input) => [input.dataset.harm, input.value]).filter(([, value]) => value);
      if (!harms.length && fields.looks.value !== "prompt_attacks") throw new Error("Choose at least one kind of harm, or look only for prompt attacks.");
      if (fields.looks.value) settings.only = [fields.looks.value];
      settings.thresholds = harms.every(([, value]) => value === "4") && harms.length === 4 ? {} : Object.fromEntries(harms.map(([name, value]) => [name, Number(value)]));
    }
    if (kind === "prompt_attacks") settings.sensitivity = fields.sensitivity.value;
    if (fields.if_down) Object.assign(settings, { url: fields.url ? get("url") || null : now.url, if_down: fields.if_down.value, key_env: get("key_env") || null, timeout_seconds: whole(fields.timeout) });
    return settings;
  };
  let trial = null;
  const tryout = el("details", {}, text("summary", "Try it"));
  const node = form(rail ? `Edit ${rail.name}` : "Add guardrail", [
    el("div", { className: "fields" },
      rail ? null : field("Name", "name", { required: true, pattern: "[A-Za-z0-9._\\-]{1,64}", autocomplete: "off", title: "Letters, digits, dots, dashes and underscores" }, "People see it when it blocks something"), type), about, own,
    el("div", { className: "fields" },
      field("Checks", "who", { options: [["all", "Every request"], ["some", "Only those that name it"]], value: now.optional ? "some" : "all" }),
      field("Except", "except", { value: (now.except || []).join(", "), autocomplete: "off", placeholder: "team:legal, user:ana" }, "Teams and users that it leaves alone"),
      field("Note", "description", { value: now.description || "", autocomplete: "off" })), tryout,
  ], rail ? "Save changes" : "Add guardrail", async (fields) => {
    const name = rail?.name || fields.name.value.trim();
    await api(`guardrails/${path(name)}`, "PUT", read());
    say(`Saved ${name}`);
  });
  redraw(false);
  trial = railTrial(read, () => rail?.name || node.elements.name.value.trim() || "this-guardrail");
  tryout.append(trial.node);
  node.addEventListener("change", (event) => { if (!event.target.name.startsWith("try_")) trial.again(); });
}

async function settingsPage() {
  const settings = await api("settings");
  const whole = { limits: data.whole.limits, ...data.whole.totals };
  const facts = (rows) => el("dl", {}, rows.filter(([, value]) => value !== null && value !== undefined).map(([name, value]) => [text("dt", name), el("dd", {}, value)]));
  return [
    top("Settings"),
    el("section", { className: "panel" },
      el("div", { className: "top" }, text("h2", "Limits on the whole gateway"), admin() ? button("Change limits", () => form("Limits on the whole gateway",
        [limitFields(whole.limits, "Everything that goes through the gateway together stays within these."), modelRows(data.whole.per_model),
          limitRows("Limits on providers", "per_provider", data.whole.per_provider, [...new Set(data.routes.map((route) => route.provider))], "What goes to each provider, with all its models.", "Provider"),
          el("details", { open: Boolean(says(data.whole.per_customer)) }, text("summary", "Limits for each customer"), text("p", "For every customer that apps name in their requests and that has no limits of its own.", "hint"),
            el("div", { id: "per-customer" }, limitRow("customer", "", data.whole.per_customer))),
          el("details", {}, text("summary", "More settings"), raiseFields(whole.limits.temporary_budget), resetFor("gateway", "", "the whole gateway"))], "Save limits",
        async (fields) => {
          await api("limits", "PUT", { limits: { ...readLimits(fields), temporary_budget: readRaise(fields, whole.limits.temporary_budget) }, per_model: readRows("per_model"), per_provider: readRows("per_provider"),
            per_customer: $("dialog #per-customer > fieldset").read() });
          say("Limits saved");
        })) : null),
      budgets(whole).length ? budgets(whole).map((budget) => gauge(budget, true)) : text("p", `No budget for everything together. ${usd(whole.spent_micros)} spent so far.`),
      rates(whole).map((line) => text("p", line)), narrower(data.whole.per_model), narrower(data.whole.per_provider),
      says(data.whole.per_customer) ? small(`Each customer: ${says(data.whole.per_customer)}`) : null, budgets(whole).length ? gaugeKey() : null),
    el("section", { className: "panel" },
      el("div", { className: "top" }, text("h2", "Logging and alerts"), admin() ? el("div", { className: "actions" }, settings.logging.length ? button("Send a test", testLogging) : null, button("Add destination", () => destinationForm(null))) : null),
      table([["Goes to"], ["Delivered", "num"], ["Waiting", "num"], ["Lost", "num"], ...(admin() && settings.destinations.length ? [[""]] : [])], sinkRows(settings),
      admin() ? "Nothing is sent anywhere. Add a destination for a team or for everyone, or set logging in the config file." : "Nothing is sent anywhere."),
      text("p", aboutText(settings), "hint")),
    el("section", { className: "panel" }, text("h2", "This gateway"), facts([
      ["Version", data.version], ["Records", settings.database],
      ["Sign-in", settings.sso ? `${settings.sso.name}, ${settings.sso.issuer}` : "Admin key and sign-in links"],
      ...(settings.scim ? [["User sync", `${plural(settings.scim.users, "user")} and ${plural(settings.scim.groups, "group")} from your directory${settings.scim.changed_ms ? `, last change ${when(settings.scim.changed_ms)}` : ""}`]] : []),
      ["Models", `${count(data.routes.length)} set up`],
      ["Keys", keysFrom(settings.secrets)],
      ["API", el("a", { href: "/admin/api-docs", textContent: "Do all this from a program" })],
    ])),
  ];
}
function aboutText({ prompts_logged: sent, prompts_kept_days: days }) {
  if (!days) return sent ? "Prompts and answers go to the services that can hold them." : "Prompts and answers are never logged.";
  return `Prompts and answers stay in the gateway's database for ${plural(days, "day")}, where you read them under Requests. ${sent ? "They also go to the services that can hold them." : "They go nowhere else."}`;
}
const whose = (only) => (only ? [["Team", only.teams], ["Key", only.keys]].filter(([, names]) => names?.length).map(([kind, names]) => `${kind}${names.length > 1 ? "s" : ""} ${names.join(", ")}`).join("; ") : "");
// A webhook can have a row for requests and one for alerts. What can be done is next to the first.
function sinkRows({ logging, destinations }) {
  const acts = (one) => one ? [one.settings ? button("Edit", () => destinationForm(one), "plain") : null, button("Remove", () => confirm(`Remove ${one.name}?`, "Nothing new goes there from now on. What it has stays there.", "Remove destination",
    async () => { await api(`logging/destinations/${path(one.name)}`, "DELETE"); say(`Removed ${one.name}`); }), "plain danger")] : text("div", "In the config file", "hint");
  const seen = new Set();
  const more = (one, name) => {
    if (!admin() || !destinations.length) return [];
    const first = !seen.has(name);
    seen.add(name);
    return [first ? acts(one) : ""];
  };
  const about = (one) => (one ? [small([DESTINATIONS[one.type][0], whose(one.only)].filter(Boolean).join(", ")), one.problem ? el("small", { className: "bad", textContent: `Doesn't work: ${one.problem}` }) : null] : null);
  const rows = logging.map((sink) => {
    const one = destinations.find((other) => other.name === sink.name);
    return [[text("span", sink.name, "name"), small(sink.serves ? `Read from ${sink.serves}` : sink.alerts ? "Alerts" : "Requests"), about(one)],
      sink.sent === undefined ? "–" : count(sink.sent), sink.waiting === undefined ? "–" : count(sink.waiting),
      sink.lost === undefined ? "–" : text("span", count(sink.lost), sink.lost ? "bad" : ""), ...more(one, sink.name)];
  });
  const idle = destinations.filter((one) => !logging.some((sink) => sink.name === one.name));
  return [...rows, ...idle.map((one) => [[text("span", one.name, "name"), about(one)], "–", "–", "–", ...more(one, one.name)])];
}
// What each kind is, and its fields: name, label, more about the control, and a hint.
const variable = (example) => ({ required: true, placeholder: `RELAYORB_LOG_${example}`, spellcheck: false });
const VARIABLE_HINT = "The name of a variable where the gateway runs, not the key itself. It starts with RELAYORB_LOG_.";
const ALERTS_ONLY = ["slack", "microsoft_teams", "pagerduty", "email"];
const DESTINATIONS = {
  langfuse: ["Langfuse", [["project", "Public key", { required: true, placeholder: "pk-lf-…" }], ["secret_key_env", "Variable with its secret key", variable("LANGFUSE"), VARIABLE_HINT], ["url", "Address", { type: "url", placeholder: "https://cloud.langfuse.com" }]]],
  opentelemetry: ["OpenTelemetry", [["endpoint", "Address", { type: "url", required: true, placeholder: "https://collector.example.com:4318" }, "For OTLP over HTTP, without /v1/traces"], ["headers_env", "Variable with its headers", { ...variable("OTEL"), required: false }, "Holds name=value, with commas in between. Its own name starts with RELAYORB_LOG_."]]],
  tracing: ["Tracing tool", [["service", "Tool", { options: [["langsmith", "LangSmith (beta)"], ["braintrust", "Braintrust (beta)"], ["arize", "Arize (beta)"], ["phoenix", "Phoenix"], ["posthog", "PostHog (beta)"], ["mlflow", "MLflow"], ["weave", "W&B Weave (beta)"], ["opik", "Opik (beta)"]] }], ["project", "Project", {}, "Its name. For MLflow, the ID of the experiment."], ["space", "Space", {}, "Arize's space ID, Opik's workspace or Weave's entity. Leave it empty for the others."],
    ["api_key_env", "Variable with the API key", { ...variable("TRACES"), required: false }, `${VARIABLE_HINT} Phoenix and MLflow may need none.`], ["url", "Address", { type: "url", placeholder: "https://eu.api.smith.langchain.com/otel" }, "For another region or a server of your own, without /v1/traces"]]],
  webhook: ["Webhook", [["url", "Address", { type: "url", required: true, placeholder: "https://example.com/hook" }], ["secret_env", "Variable with the signing secret", variable("HOOK"), VARIABLE_HINT], ["headers_env", "Variable with headers", { placeholder: "RELAYORB_LOG_HOOK_HEADERS" }, "Optional, written as name=value,name2=value2"]]],
  s3: ["S3 storage", [["bucket", "Bucket", { required: true }], ["region", "Region", { placeholder: "us-east-1" }], ["prefix", "Start of each file's name", { placeholder: "relayorb/" }], ["endpoint", "Address, if it isn't Amazon's", { type: "url" }],
    ["access_key_id_env", "Variable with the access key ID", variable("S3_ID"), "Its name starts with RELAYORB_LOG_."], ["secret_access_key_env", "Variable with the secret key", variable("S3_KEY"), "Its name starts with RELAYORB_LOG_."]]],
  datadog: ["Datadog (beta)", [["api_key_env", "Variable with the API key", variable("DATADOG"), VARIABLE_HINT], ["site", "Site", { placeholder: "datadoghq.com" }], ["ml_app", "Name of the application", { placeholder: "relayorb" }]]],
  email: ["Email", [["server", "Mail server", { required: true, placeholder: "smtp.example.com:587" }], ["from", "From", { type: "email", required: true, placeholder: "relayorb@example.com" }], ["to", "To", { required: true, placeholder: "ops@example.com, ann@example.com" }, "Addresses with commas in between"],
    ["username", "User name", {}], ["password_env", "Variable with the password", { ...variable("SMTP"), required: false }, VARIABLE_HINT]]],
  microsoft_teams: ["Microsoft Teams (beta)", [["webhook_env", "Variable with the workflow's address", variable("TEAMS"), "Teams gets alerts about budgets, not requests. The name starts with RELAYORB_LOG_."]]],
  pagerduty: ["PagerDuty (beta)", [["routing_key_env", "Variable with the integration key", variable("PAGERDUTY"), "From an Events API v2 integration. The variable's name starts with RELAYORB_LOG_."], ["url", "Address, if the account isn't in the US", { type: "url", placeholder: "https://events.eu.pagerduty.com/v2/enqueue" }]]],
  slack: ["Slack (beta)", [["webhook_env", "Variable with the webhook's address", variable("SLACK"), "Slack gets alerts about budgets, not requests. The name starts with RELAYORB_LOG_."]]],
};
async function destinationForm(one) {
  const now = one?.settings || {};
  let teams;
  try { teams = (await api("teams")).map(({ team }) => team.name); } catch (error) { return problem(error.message); }
  const chosen = now.only?.teams || [];
  const type = field("Kind", "type", { options: Object.entries(DESTINATIONS).map(([value, [label]]) => [value, label]), value: now.type || "langfuse", disabled: Boolean(one), onchange: () => redraw() });
  const own = el("div", { className: "stack" }), list = el("div", { className: "stack", id: "some" });
  const redraw = () => {
    const kind = $("select", type).value;
    own.replaceChildren(el("div", { className: "fields" }, DESTINATIONS[kind][1].map(([name, label, props, hint]) => field(label, name, { autocomplete: "off", ...props, value: Array.isArray(now[name]) ? now[name].join(", ") : now[name] ?? props.options?.[0][0] ?? "" }, hint))),
      ...(kind === "webhook" ? [el("div", { className: "checks" }, [["requests", "Requests"], ["alerts", "Alerts about budgets"]].map(([name, label]) => el("label", {}, el("input", { type: "checkbox", name, checked: now[name] ?? true }), label)))] : []),
      ...(kind === "email" ? [el("div", { className: "checks" }, el("label", {}, el("input", { type: "checkbox", name: "owners", checked: Boolean(now.owners) }), "Also write to those who have the budget"))] : []),
      ...(ALERTS_ONLY.includes(kind) ? [] : [field("Prompts and answers", "content", { options: [["", "As the config file says"], ["yes", "Send them"], ["no", "Leave them out"]], value: now.content === undefined ? "" : now.content ? "yes" : "no" })]));
  };
  const who = field("Whose requests", "who", { options: [["some", "Those of some teams or keys"], ["all", "Everyone's"]], value: one && !now.only ? "all" : "some", onchange: (event) => { list.hidden = event.target.value === "all"; } });
  const all = [...new Set([...teams, ...chosen])];
  list.append(...[all.length ? el("fieldset", {}, text("legend", "Teams"), el("div", { className: "checks" }, all.map((name) => el("label", {}, el("input", { type: "checkbox", name: "team", value: name, checked: chosen.includes(name) }), name)))) : null,
    field("Keys", "keys", { value: (now.only?.keys || []).join(", "), autocomplete: "off", placeholder: "nightly-report, shop-*" }, "Names with commas in between. A * stands for any text.")].filter(Boolean));
  list.hidden = Boolean(one) && !now.only;
  const node = form(one ? `Edit ${one.name}` : "Add destination", [
    el("div", { className: "fields" }, one ? null : field("Name", "name", { required: true, maxLength: 200, autocomplete: "off", placeholder: "research-langfuse" }), type), own, who, list,
  ], one ? "Save changes" : "Add destination", async (fields) => {
    const name = one?.name || fields.name.value.trim(), kind = fields.type.value;
    const settings = { ...now, type: kind };
    for (const [field] of DESTINATIONS[kind][1]) {
      const value = fields[field].value.trim();
      if (value) settings[field] = value; else delete settings[field];
    }
    if (kind === "email") {
      settings.to = fields.to.value.split(",").map((one) => one.trim()).filter(Boolean);
      settings.owners = fields.owners.checked;
    }
    if (kind === "webhook") Object.assign(settings, { requests: fields.requests.checked, alerts: fields.alerts.checked });
    delete settings.content;
    if (fields.content?.value) settings.content = fields.content.value === "yes";
    delete settings.only;
    if (fields.who.value === "some") {
      const [some, keys] = [[...node.querySelectorAll("[name=team]:checked")].map((box) => box.value), fields.keys.value.split(",").map((key) => key.trim()).filter(Boolean)];
      if (!some.length && !keys.length) throw new Error("Choose a team or name a key, or send everyone's requests.");
      settings.only = { teams: some, keys };
    }
    await api(`logging/destinations/${path(name)}`, "PUT", settings);
    say(`Saved ${name}`);
  });
  redraw();
}
/** Where the keys come from, if that is a secret manager. */
function keysFrom(secrets) {
  if (!secrets) return null;
  const line = [`${secrets.variables.length} from ${secrets.from.join(", ")}, last read `, when(secrets.read_ms)];
  return secrets.error ? [...line, text("p", `Couldn't be read since: ${secrets.error}`, "bad")] : line;
}
async function testLogging(event) {
  event.target.disabled = true;
  try {
    const trials = await api("logging/test", "POST");
    const box = dialog("Test results", table([["Goes to"], ["Result"]], trials.map((trial) => [
      [text("span", trial.name, "name"), small(trial.what)], text("span", trial.said, trial.passed ? "good" : "bad")]), "Nothing to test."),
      el("div", { className: "end" }, button("Done", () => box.close(), "primary")));
  } catch (error) { problem(error.message); }
  event.target.disabled = false;
}

// ---------------------------------------------------------------- prompts

const versionOf = (prompt, number = prompt.active) => prompt.versions?.find((version) => version.version === number);
async function promptsPage() {
  const prompts = await api("prompts");
  const actions = (prompt) => [
    button("Use it", () => promptUse(prompt), "plain"),
    prompt.versions ? button(prompt.managed ? "Versions" : "Read", () => promptVersions(prompt), "plain") : null,
    admin() && prompt.managed ? [button("Edit", () => promptForm(prompt), "plain"),
      button("Remove", () => confirm(`Remove ${prompt.name}?`, "Requests that name it are refused from then on.", "Remove prompt",
        async () => { await api(`prompts/${path(prompt.name)}`, "DELETE"); say(`Removed ${prompt.name}`); }), "plain danger")] : null,
  ];
  return [
    top("Prompts", admin() ? button("Add prompt", () => promptForm(null), "primary") : null),
    el("section", { className: "panel" }, table([["Name"], ["Variables"], ["Model"], ["Version"], [""]], prompts.map((prompt) => {
      const version = versionOf(prompt);
      return [
        [text("span", prompt.name, "name"), prompt.description ? small(prompt.description) : null],
        prompt.variables.length ? prompt.variables.join(", ") : "–",
        prompt.model || "The request's",
        prompt.managed ? [String(prompt.active), version ? small(`${when(version.created_ms)}, ${version.by}`) : null] : "–",
        [actions(prompt), admin() && !prompt.managed ? text("div", "In the config file", "hint") : null],
      ];
    }), "No prompts yet. Apps can name a prompt that is kept here, so you can change its words without changing the app.")),
  ];
}
function promptUse(prompt) {
  const variables = Object.fromEntries(prompt.variables.map((name) => [name, "..."]));
  const body = { ...(prompt.model ? {} : { model: modelNames().find((name) => !name.includes("*")) || "MODEL" }), prompt_id: prompt.name,
    ...(prompt.variables.length ? { prompt_variables: variables } : {}), messages: [{ role: "user", content: "Hello" }] };
  const extra = JSON.stringify({ prompt_id: body.prompt_id, prompt_variables: body.prompt_variables });
  const box = dialog(`Use ${prompt.name}`, text("p", "Name the prompt in a request. Its messages go before the ones that you send."),
    copyable("curl", `curl ${location.origin}/v1/chat/completions \\\n  -H "Authorization: Bearer KEY" -H "Content-Type: application/json" \\\n  -d '${JSON.stringify(body, null, 2)}'`),
    copyable("Python with the OpenAI SDK", `client.chat.completions.create(\n    model=${JSON.stringify(prompt.model || body.model)},\n    messages=[{"role": "user", "content": "Hello"}],\n    extra_body=${extra},\n)`),
    text("p", `Add "prompt_version" to stay with one version, whatever is changed here.`, "hint"),
    el("div", { className: "end" }, button("Done", () => box.close(), "primary")));
}
const SPEAKERS = { system: "System", user: "User", assistant: "Assistant" };
function promptText(prompt) {
  const settings = Object.entries(prompt.settings || {}).map(([name, value]) => `${name}: ${JSON.stringify(value)}`);
  return [prompt.messages.map((message) => el("div", { className: "copy" }, text("h3", SPEAKERS[message.role]), text("pre", message.content))),
    prompt.model || settings.length ? text("p", [prompt.model && `Model: ${prompt.model}`, ...settings].filter(Boolean).join(", "), "hint") : null];
}
function promptVersions(prompt) {
  const box = dialog(prompt.name, [...prompt.versions].reverse().map((version) => {
    const active = version.version === prompt.active;
    const title = prompt.managed ? `Version ${version.version}, ${when(version.created_ms)}, ${version.by}` : "From the config file";
    return el("details", { open: active }, el("summary", {}, title, active && prompt.managed ? text("span", " in use", "good") : ""), el("div", { className: "fields one" }, promptText(version),
      admin() && prompt.managed && !active ? el("div", {}, button("Use this version", async () => {
        try {
          await api(`prompts/${path(prompt.name)}/active`, "PUT", { version: version.version });
          box.close();
          say(`Requests get version ${version.version} now`);
        } catch (error) { box.close(); problem(error.message); }
      })) : null));
  }), el("div", { className: "end" }, button("Close", () => box.close(), "primary")));
}
function promptForm(prompt) {
  const now = (prompt && versionOf(prompt)) || { messages: [{ role: "system", content: "" }], settings: {} };
  const { temperature, max_tokens: longest, ...others } = now.settings || {};
  const list = el("div", { className: "messages" });
  const add = (message = { role: "user", content: "" }) => {
    const row = el("div", { className: "message" },
      el("div", { className: "head" }, field("From", "role", { value: message.role, options: Object.entries(SPEAKERS) }),
        button("Remove", () => { row.remove(); }, "plain")),
      field("Text", "content", { rows: 5, value: message.content }));
    list.append(row);
    return row;
  };
  now.messages.forEach(add);
  form(prompt ? `Edit ${prompt.name}` : "Add prompt", [
    prompt ? null : field("Name", "name", { required: true, pattern: "[A-Za-z0-9._\\-\\/]{1,100}", autocomplete: "off", title: "Letters, digits, dots, slashes, dashes and underscores" }, "Requests send it as prompt_id"),
    field("What it's for", "description", { value: now.description || "", autocomplete: "off" }),
    el("fieldset", {}, text("legend", "Messages"), text("p", "Write {{name}} where a request fills something in.", "hint"), list,
      el("div", {}, button("Add message", () => $("textarea", add()).focus()))),
    field("Model", "model", { value: now.model || "", options: [["", "The one in the request"], ...[...new Set([...modelNames(), ...(now.model ? [now.model] : [])])].filter((name) => !name.includes("*")).map((name) => [name, name])] },
      "If you choose one, it replaces the request's"),
    el("details", { open: Object.keys(now.settings || {}).length > 0 }, text("summary", "More settings"), text("p", "For requests that don't set these themselves.", "hint"), el("div", { className: "fields" },
      field("Temperature", "temperature", { type: "number", min: 0, max: 2, step: "any", value: temperature ?? "" }),
      field("Longest answer, in tokens", "longest", { type: "number", min: 1, step: 1, value: longest ?? "" })),
    el("div", { className: "fields one" }, field("Others, as JSON", "others", { rows: 3, value: Object.keys(others).length ? JSON.stringify(others, null, 2) : "", spellcheck: false, placeholder: '{ "top_p": 0.9 }' }))),
  ], prompt ? "Save new version" : "Add prompt", async (fields) => {
    const name = prompt?.name || fields.name.value.trim();
    const messages = [...list.children].map((row) => ({ role: $("select", row).value, content: $("textarea", row).value })).filter((message) => message.content.trim());
    if (!messages.length) throw new Error("Write at least one message.");
    let settings = {};
    try { if (fields.others.value.trim()) settings = JSON.parse(fields.others.value); } catch { throw new Error("The other settings aren't valid JSON."); }
    if (fields.temperature.value !== "") settings.temperature = Number(fields.temperature.value);
    if (whole(fields.longest)) settings.max_tokens = whole(fields.longest);
    const saved = await api(`prompts/${path(name)}`, "PUT", { description: fields.description.value.trim() || null, messages, model: fields.model.value || null, settings });
    say(`Saved ${name}, version ${saved.version}`);
  });
}

const ACTIONS = { activate: "went to another version of", add: "added", change: "changed", remove: "removed", revoke: "revoked", rotate: "made a new secret for", link: "made a sign-in link for", start: "signed in", end: "signed out", reconcile: "corrected the cost of", reset: "set back the spending of" };
const auditView = { before: [] };
async function auditPage() {
  const last = auditView.before.at(-1);
  const rows = await api("audit?" + new URLSearchParams({ limit: 50, search: auditView.search || "", ...(last && { before_ms: last }) }));
  const say = (row) => {
    const [kind, action] = row.action.split(".");
    if (kind === "session") return ACTIONS[action];
    if (kind === "limits") return "changed the limits on the whole gateway";
    if (kind === "import") return `imported ${row.target}`;
    const what = { route: "model", pool: "group", mcp: "MCP server", agent: "agent", agent_stop: "the block on agent", guardrail: "guardrail", models: "access list", gateway: "the whole gateway", team_member: "member" }[kind] || kind;
    return `${ACTIONS[action] || action} ${what} ${row.target}`;
  };
  return [
    top("Audit log", field("Search", "search", { type: "search", value: auditView.search || "", placeholder: "Who or what", onchange: (event) => { auditView.search = event.target.value; auditView.before = []; show(); } })),
    el("section", { className: "panel" }, table([["Time"], ["Who"], ["What"], [""]], rows.map((row) => [when(row.at_ms), text("span", row.actor, "name"), say(row),
      button("Details", () => { const box = dialog("Change", el("dl", {}, text("dt", "Who"), text("dd", row.actor), text("dt", "What"), text("dd", say(row)), text("dt", "Time"), text("dd", when(row.at_ms))),
        copyable("Values", JSON.stringify(row.detail, null, 2)), el("div", { className: "end" }, button("Close", () => box.close(), "primary"))); }, "plain")]), auditView.search ? "Nothing fits. Try other words." : "Nothing has been changed yet."),
    el("div", { className: "actions" }, last ? button("Newer", () => { auditView.before.pop(); show(); }) : null,
      rows.length === 50 ? button("Older", () => { auditView.before.push(rows.at(-1).at_ms); show(); }) : null)),
  ];
}

// ---------------------------------------------------------------- moving around

// ---------------------------------------------------------------- playground

// It asks the gateway as any client does, with a key of its own, so limits, guardrails and the
// list of requests see it. The page is made once and stays as it is while others are open.
const play = { page: null, key: null, models: [], kind: "chat", columns: [], running: null, picture: null, last: null, renewing: null, team: null };
const PLAY_KINDS = {
  chat: ["Chat", "chat", "Ask anything"],
  image: ["Image", "image_generation", "Describe the image"],
  speech: ["Speech", "audio_speech", "Text to read out"],
  transcription: ["Transcription", "audio_transcription", ""],
  video: ["Video", "video_generation", "Describe the video"],
};
const PLAY_BUDGET = 5e6;
/** The secret of the key for this tab, which is made or renewed when it's first needed, or when `refused` is the one it has. */
async function playKey(refused = null) {
  const kept = `relayorb-playground ${me.operator ? "" : me.name}`, has = sessionStorage.getItem(kept);
  if (has && has !== refused) return has;
  // Several answers can ask at once, and each new secret ends the one before.
  play.renewing ??= playRenew(kept).finally(() => { play.renewing = null; });
  return play.renewing;
}
async function playRenew(kept) {
  data = await api("overview");
  const start = `playground-${(me.operator ? "admin" : me.name).replace(/[^A-Za-z0-9._-]/g, "-")}`.slice(0, 56);
  const own = data.apps.filter((key) => key.source === "key" && (key.app === start || key.app.startsWith(`${start}-`)));
  // Someone who only manages a team can't have a key in it, but can make one for the team.
  const member = me.member_of || [], managed = Object.keys(me.teams || {}).filter((team) => !member.includes(team));
  const usable = own.find((key) => active(key) && !key.blocked && (me.operator ? !key.user : key.user === me.name || !key.user && managed.includes(key.team)) && (!play.team || key.team === play.team));
  let made;
  if (usable) {
    made = await api(`keys/${path(usable.app)}/rotate`, "POST");
  } else {
    let name = data.apps.some((key) => key.app === start) ? `${start}-${crypto.randomUUID().slice(0, 6)}` : start;
    // Without a budget of one's own, one of the teams has to have one.
    const choices = play.team ? [play.team] : member.length === 1 ? [...member, ...managed] : [null, ...member, ...managed];
    while (!made) {
      try {
        made = await api("keys", "POST", { name, settings: { allowed_routes: ["*"], allowed_mcp: [], daily_budget_micros: PLAY_BUDGET, note: "For the playground in the dashboard",
          user: me.operator || managed.includes(choices[0]) ? null : me.name, team: choices[0] } });
      } catch (error) {
        // Others may have the name, or had it once.
        if (name === start && error.message.includes("already used")) name = `${start}-${crypto.randomUUID().slice(0, 6)}`;
        else if (choices.length > 1 && error.message.includes("budget first")) choices.shift();
        else throw error;
      }
    }
  }
  sessionStorage.setItem(kept, made.key);
  data = await api("overview");
  play.key = made.name;
  return made.key;
}
async function playCall(route, options = {}, again = true) {
  const key = await playKey();
  let response;
  try {
    response = await fetch(`/v1/${route}`, { ...options, credentials: "omit", headers: { ...options.headers, authorization: `Bearer ${key}` } });
  } catch (error) {
    if (error.name === "AbortError") throw error;
    throw new Error("The gateway doesn't answer. Check that it's running.");
  }
  if (response.status === 401 && again) {
    await playKey(key);
    return playCall(route, options, false);
  }
  if (!response.ok) {
    const answer = await response.json().catch(() => ({}));
    throw new Error(answer.error?.message || answer.message || `The gateway answered with status ${response.status}.`);
  }
  return response;
}
const playJson = (route, body, signal) => playCall(route, { method: "POST", signal, headers: { "content-type": "application/json" }, body: JSON.stringify(body) });
/** Reads server-sent events and hands over the data of each, and comments under `comment`. */
async function readEvents(response, take) {
  const reader = response.body.pipeThrough(new TextDecoderStream()).getReader();
  let rest = "";
  for (;;) {
    const { value, done } = await reader.read();
    if (done) return;
    rest += value;
    const lines = rest.split(/\r?\n/);
    rest = lines.pop();
    for (const line of lines) {
      if (line.startsWith("data:") && line.slice(5).trim() !== "[DONE]") take(JSON.parse(line.slice(5)));
    }
  }
}
const seconds = (ms) => (ms < 1000 ? `${Math.round(ms)} ms` : `${(ms / 1000).toFixed(1)} s`);

function playModels() {
  const mode = PLAY_KINDS[play.kind][1];
  return play.models.filter((model) => model.mode === mode || (!model.mode && play.kind === "chat")).map((model) => model.name);
}
function playNames(column, names, chosen) {
  column.model.replaceChildren(...names.map((name) => el("option", { value: name, textContent: name })));
  column.model.value = names.includes(chosen) ? chosen : names[0] ?? "";
}
function playColumn(model) {
  const column = { messages: [], list: el("ol", { className: "talk" }) };
  const names = playModels();
  column.model = el("select", { "aria-label": "Model" });
  playNames(column, names, model);
  column.node = el("section", { className: "panel column", "aria-label": "Answers" }, el("div", { className: "head" }, column.model,
    button("Remove", () => { play.columns = play.columns.filter((one) => one !== column); playDraw(); }, "plain")), column.list);
  return column;
}
/** Keeps the end of the answers in view, unless someone has scrolled up to read. */
function playFollow(always = false) {
  const page = document.documentElement;
  if (current() === "playground" && (always || page.scrollHeight - page.scrollTop - page.clientHeight < 120)) scrollTo(0, page.scrollHeight);
}
function playSaid(column, who, className = "") {
  const body = el("div", { className: "said" }), foot = text("small", "", "muted");
  column.list.append(el("li", { className }, text("h4", who), body, foot));
  playFollow(true);
  return { body, foot };
}
/** What an answer took and cost, as far as it's known. */
const playFoot = ({ began, first, input, output, cost }) => [seconds(performance.now() - began), first ? `${seconds(first - began)} to the first word` : null,
  input !== undefined ? `${count(input)} tokens in, ${count(output || 0)} out` : null, cost !== undefined && cost !== null ? usd(cost) : null].filter(Boolean).join(", ");
const costOf = (response) => { const cost = response.headers.get("x-relayorb-cost-micros"); return cost === null ? undefined : Number(cost); };

async function playChat(column, fields, signal) {
  const words = fields.prompt.value.trim();
  const content = play.picture ? [{ type: "text", text: words }, { type: "image_url", image_url: { url: play.picture } }] : words;
  const asked = playSaid(column, "You");
  asked.body.append(text("p", words));
  if (play.picture) asked.body.append(el("img", { src: play.picture, alt: "The picture you added" }));
  const messages = [...column.messages, { role: "user", content }];
  const system = fields.system.value.trim();
  const body = { model: column.model.value, messages: [...(system ? [{ role: "system", content: system }] : []), ...messages], stream: true, stream_options: { include_usage: true },
    ...(fields.temperature.value ? { temperature: Number(fields.temperature.value) } : {}), ...(whole(fields.longest) ? { max_completion_tokens: whole(fields.longest) } : {}),
    ...(fields.effort.value ? { reasoning_effort: fields.effort.value } : {}), ...(fields.search.checked ? { web_search_options: {} } : {}) };
  play.last = ["chat/completions", { ...body, stream: undefined, stream_options: undefined }];
  const answer = playSaid(column, column.model.value, "answer"), said = text("p", ""), thought = text("p", "", "muted");
  answer.body.append(said);
  const facts = { began: performance.now() };
  try {
    const response = await playJson("chat/completions", body, signal);
    await readEvents(response, (event) => {
      if (event.error) throw new Error(event.error.message || "The answer broke off.");
      const delta = event.choices?.[0]?.delta || {};
      const thinking = delta.reasoning_content ?? delta.reasoning;
      if (typeof thinking === "string" && thinking) {
        if (!thought.isConnected) answer.body.prepend(el("details", {}, text("summary", "Thinking"), thought));
        thought.append(thinking);
      }
      if (delta.content) { facts.first ??= performance.now(); said.append(delta.content); playFollow(); }
      if (event.usage) Object.assign(facts, { input: event.usage.prompt_tokens, output: event.usage.completion_tokens, cost: event.usage.cost === undefined ? undefined : event.usage.cost * 1e6 });
    });
    if (!said.textContent) said.replaceChildren(text("em", "The model answered without text.", "muted"));
    column.messages = [...messages, { role: "assistant", content: said.textContent }];
  } finally {
    answer.foot.textContent = playFoot(facts);
  }
}
async function playMake(column, fields, signal) {
  const model = column.model.value, prompt = fields.prompt.value.trim(), facts = { began: performance.now() };
  if (prompt) playSaid(column, "You").body.append(text("p", prompt));
  const answer = playSaid(column, model, "answer");
  const file = (blob, kind) => {
    const url = URL.createObjectURL(blob);
    answer.body.replaceChildren(kind === "image" ? el("img", { src: url, alt: prompt }) : el(kind, { src: url, controls: true }), el("a", { href: url, download: `relayorb.${blob.type.split("/")[1]?.split("+")[0] || "bin"}`, textContent: "Save" }));
  };
  answer.body.append(text("p", "Working…", "muted"));
  if (play.kind === "image") {
    const body = { model, prompt, ...(fields.size.value ? { size: fields.size.value } : {}) };
    play.last = ["images/generations", body];
    const response = await playJson("images/generations", body, signal);
    const made = (await response.json()).data[0];
    if (made.b64_json) {
      const kind = { "/9j/": "jpeg", UklG: "webp", PHN2: "svg+xml" }[made.b64_json.slice(0, 4)] || "png";
      file(new Blob([Uint8Array.from(atob(made.b64_json), (letter) => letter.charCodeAt(0))], { type: `image/${kind}` }), "image");
    } else {
      answer.body.replaceChildren(el("a", { href: made.url, target: "_blank", rel: "noreferrer", textContent: "Open the image" }));
    }
    facts.cost = costOf(response);
  } else if (play.kind === "speech") {
    const body = { model, input: prompt, voice: fields.voice.value.trim() || "alloy" };
    play.last = ["audio/speech", body];
    const response = await playJson("audio/speech", body, signal);
    file(await response.blob(), "audio");
    facts.cost = costOf(response);
  } else if (play.kind === "transcription") {
    const sound = fields.sound.files[0];
    if (!sound) throw new Error("Choose a recording first.");
    const body = new FormData();
    body.append("model", model);
    body.append("file", sound);
    play.last = ["audio/transcriptions", null, model];
    const response = await playCall("audio/transcriptions", { method: "POST", signal, body });
    answer.body.replaceChildren(text("p", (await response.json()).text));
    facts.cost = costOf(response);
  } else {
    const body = { model, prompt, seconds: fields.seconds.value || "4", ...(fields.shape.value ? { size: fields.shape.value } : {}) };
    play.last = ["videos", body];
    let video = await (await playJson("videos", body, signal)).json();
    while (!["completed", "failed"].includes(video.status)) {
      answer.body.replaceChildren(text("p", video.progress ? `Working, ${video.progress}%…` : "Working…", "muted"));
      await new Promise((resolve) => setTimeout(resolve, 3000));
      video = await (await playCall(`videos/${path(video.id)}`, { signal })).json();
    }
    if (video.status === "failed") throw new Error(video.error?.message || "The provider couldn't make the video.");
    file(await (await playCall(`videos/${path(video.id)}/content`, { signal })).blob(), "video");
  }
  answer.foot.textContent = playFoot(facts);
}
async function playSend(event) {
  event.preventDefault();
  const fields = event.target.elements;
  if (play.running) return play.running.abort();
  if (!play.columns.length || (play.kind !== "transcription" && !fields.prompt.value.trim())) return null;
  play.running = new AbortController();
  fields.send.textContent = "Stop";
  const { signal } = play.running;
  const all = play.columns.map((column) => (play.kind === "chat" ? playChat : playMake)(column, fields, signal).catch((error) => {
    const last = column.list.lastElementChild;
    $(".said", last).querySelectorAll("p.muted").forEach((line) => line.textContent.startsWith("Working") && line.remove());
    $(".said", last).append(text("p", error.name === "AbortError" ? "Stopped." : error.message, error.name === "AbortError" ? "muted" : "bad"));
  }));
  if (play.kind === "chat") { fields.prompt.value = ""; play.picture = null; $("#play-picture", play.page).textContent = "Add a picture"; }
  await Promise.all(all);
  play.running = null;
  fields.send.textContent = "Send";
  fields.prompt.focus();
  return null;
}
function playCode() {
  if (!play.last) return problem("Send something first. Then this shows the code for it.");
  const [route, body, model] = play.last, base = location.origin;
  const plain = body && JSON.parse(JSON.stringify(body));
  const python = (value) => JSON.stringify(value, null, 4).replace(/^( *"[^"]+": )(true|false|null)(,?)$/gm, (_, name, word, end) => name + { true: "True", false: "False", null: "None" }[word] + end);
  const call = { "chat/completions": "chat.completions.create", "images/generations": "images.generate", "audio/speech": "audio.speech.create", videos: "videos.create_and_poll" }[route];
  const box = dialog("Code for the last request", text("p", "Put one of your keys in place of KEY."),
    copyable("curl", plain ? `curl ${base}/v1/${route} \\\n  -H "Authorization: Bearer $KEY" -H "Content-Type: application/json" \\\n  -d '${JSON.stringify(plain, null, 2).replaceAll("'", "'\\''")}'` : `curl ${base}/v1/${route} -H "Authorization: Bearer $KEY" \\\n  -F model=${model} -F file=@recording.mp3`),
    copyable("Python", `from openai import OpenAI\n\nclient = OpenAI(base_url="${base}/v1", api_key="KEY")\n` + (plain ? `answer = client.${call}(**${python(plain)})` : `answer = client.audio.transcriptions.create(model=${JSON.stringify(model)}, file=open("recording.mp3", "rb"))`)),
    copyable("JavaScript", `import OpenAI from "openai";\n\nconst client = new OpenAI({ baseURL: "${base}/v1", apiKey: "KEY" });\n` + (plain ? `const answer = await client.${call.replace("create_and_poll", "createAndPoll")}(${JSON.stringify(plain, null, 2)});` : `const answer = await client.audio.transcriptions.create({ model: ${JSON.stringify(model)}, file: fs.createReadStream("recording.mp3") });`)),
    el("div", { className: "end" }, button("Done", () => box.close(), "primary")));
  return null;
}
/** Shows what belongs to the chosen kind. */
function playDraw() {
  const kind = play.kind, names = playModels();
  play.columns.forEach((column) => { $("button", column.node).hidden = play.columns.length === 1; });
  $("#play-columns", play.page).replaceChildren(...(names.length ? play.columns.map((column) => column.node) : [text("p", kind === "chat" ? "This key can't use any model for chat." : `None of the models that you may use is for this. Admins add them under Models.`, "nothing")]));
  play.page.querySelectorAll("[data-for]").forEach((part) => { part.hidden = !part.dataset.for.split(" ").includes(kind); });
  $("#play-more", play.page).hidden = play.columns.length >= 4 || names.length < 2;
  $("[name=prompt]", play.page).placeholder = PLAY_KINDS[kind][2];
  $("#play-key", play.page).replaceChildren(play.key ? `Counts for the key ${play.key}. ` : "", play.key ? el("a", { href: "#/keys", textContent: "Change its limits" }) : "");
}
function playReset() {
  play.running?.abort();
  play.columns = [playColumn(play.columns[0]?.model.value)];
  play.last = null;
  playDraw();
}
async function playgroundPage() {
  const mine = me.member_of || [];
  if (!me.needs_team || mine.length < 2) play.team = null;
  else if (!mine.includes(play.team)) {
    // The key in this tab may be older than the page.
    const kept = `relayorb-playground-team ${me.name}`, last = sessionStorage.getItem(kept);
    play.team = mine.includes(last) ? last : mine[0];
    if (play.team !== last) sessionStorage.removeItem(`relayorb-playground ${me.name}`);
    sessionStorage.setItem(kept, play.team);
  }
  const problems = await playCall("model/info").then((response) => response.json()).then(({ data: models }) => {
    // A group has an entry for each of its routes.
    const all = new Map(models.map((model) => [model.model_name, { name: model.model_name, mode: model.model_info.mode }]).reverse());
    play.models = [...all.values()].reverse().filter((model) => !model.name.includes("*"));
  }).catch((error) => error);
  if (problems) throw problems;
  play.key ??= data.apps.filter((key) => key.app.startsWith("playground-") && active(key) && (me.operator || key.user === me.name)).at(-1)?.app;
  if (play.page && play.owner === me.name) {
    if (!play.running) {
      play.columns.forEach((column) => playNames(column, playModels(), column.model.value));
      playDraw();
    }
    return [play.page];
  }
  play.owner = me.name;
  const picture = el("input", { type: "file", accept: "image/png,image/jpeg,image/webp,image/gif", hidden: true, onchange: (event) => {
    const [chosen] = event.target.files;
    event.target.value = "";
    if (!chosen) return;
    const reader = new FileReader();
    reader.onload = () => { play.picture = reader.result; $("#play-picture", play.page).textContent = `Without ${chosen.name}`; };
    reader.readAsDataURL(chosen);
  } });
  const some = (kinds, ...parts) => el("div", { className: "fields", "data-for": kinds }, parts);
  const controls = el("form", { className: "panel", onsubmit: playSend },
    el("div", { className: "field", "data-for": "chat image speech video" }, el("textarea", { name: "prompt", rows: 2, "aria-label": "Your message", onkeydown: (event) => {
      if (event.key === "Enter" && !event.shiftKey && !event.isComposing) { event.preventDefault(); if (!play.running) event.target.form.requestSubmit(); }
    } })),
    some("transcription", field("Recording", "sound", { type: "file", accept: "audio/*,video/mp4,video/webm" })),
    some("image", field("Size", "size", { options: [["", "The model's own"], ["1024x1024", "Square"], ["1536x1024", "Wide"], ["1024x1536", "Tall"]] })),
    some("speech", field("Voice", "voice", { value: "alloy", autocomplete: "off" }, "Names differ by provider")),
    some("video", field("Seconds", "seconds", { type: "number", min: 1, max: 60, value: 4 }), field("Size", "shape", { options: [["", "720p"], ["1280x720", "Wide, 720p"], ["720x1280", "Tall, 720p"], ["1920x1080", "Wide, 1080p"], ["1080x1920", "Tall, 1080p"]] })),
    el("details", { "data-for": "chat" }, text("summary", "Settings"), el("div", { className: "fields one" }, field("Instructions", "system", { rows: 2 }, "Go before the conversation, as a system message")),
      el("div", { className: "fields" }, field("Temperature", "temperature", { type: "number", min: 0, max: 2, step: "any", placeholder: "The model's own" }), field("Longest answer, tokens", "longest", { type: "number", min: 1, placeholder: "The model's own" }),
        field("Thinking", "effort", { options: [["", "The model's own"], ["low", "Low"], ["medium", "Medium"], ["high", "High"]] })), check("Search the web", "search", false)),
    el("div", { className: "end" }, el("small", { id: "play-key", className: "muted" }), picture,
      el("button", { type: "button", id: "play-picture", className: "plain", "data-for": "chat", textContent: "Add a picture", onclick: (event) => {
        if (play.picture) { play.picture = null; event.target.textContent = "Add a picture"; } else picture.click();
      } }), el("button", { name: "send", className: "primary", textContent: "Send" })));
  const team = play.team ? field("Counts for", "team", { options: mine.map((name) => [name, name]), value: play.team, onchange: (event) => {
    play.team = event.target.value;
    sessionStorage.setItem(`relayorb-playground-team ${me.name}`, play.team);
    // The next request gets the key of that team.
    sessionStorage.removeItem(`relayorb-playground ${me.name}`);
  } }) : null;
  const kind = field("For", "kind", { options: Object.entries(PLAY_KINDS).map(([value, [label]]) => [value, label]), value: play.kind, onchange: (event) => { play.kind = event.target.value; playReset(); } });
  play.page = el("div", { className: "play" }, top("Playground", kind, team, el("button", { type: "button", id: "play-more", textContent: "Compare with another", onclick: () => {
    const used = play.columns.map((column) => column.model.value);
    play.columns.push(playColumn(playModels().find((name) => !used.includes(name))));
    playDraw();
  } }), button("Code", playCode), button("Start over", playReset)), el("div", { id: "play-columns" }), controls);
  playReset();
  return [play.page];
}

const PAGES = {
  overview: ["Overview", overviewPage], usage: ["Usage", usagePage], requests: ["Requests", requestsPage], playground: ["Playground", playgroundPage, () => canMakeKeys()], keys: ["Keys", keysPage],
  organizations: ["Organizations", organizationsPage, () => seesAll() || !!me.organizations?.length], teams: ["Teams", teamsPage], users: ["Users", usersPage, seesAll], customers: ["Customers", customersPage, seesAll], models: ["Models", modelsPage], prompts: ["Prompts", promptsPage], mcp: ["MCP servers", toolsPage], agents: ["Agents", agentsPage], guardrails: ["Guardrails", railsPage],
  settings: ["Settings", settingsPage, seesAll], audit: ["Audit log", auditPage, () => seesAll() || !!me.organizations?.length],
};
const current = () => {
  const name = location.hash.replace("#/", "");
  return PAGES[name] && (!PAGES[name][2] || PAGES[name][2]()) ? name : "overview";
};
let turn = 0;
// Redraws part of the page, and keeps the focus on the same field, link or button.
function redraw(part, content) {
  const alike = (one) => [...part.querySelectorAll("a, button, input, select, summary")].filter((other) => other.tagName === one.tagName
    && (one.name || one.textContent) === (other.name || other.textContent));
  const held = part.contains(document.activeElement) ? document.activeElement : null;
  const place = held && alike(held).indexOf(held);
  part.replaceChildren(...content);
  if (held) alike(held)[place]?.focus({ preventScroll: true });
}
async function show() {
  if (!me) return;
  const mine = ++turn, name = current();
  redraw($("#nav"), Object.entries(PAGES).filter(([, page]) => !page[2] || page[2]()).map(([page, [title]]) =>
    el("a", { href: "#/" + page, textContent: title, "aria-current": page === name ? "page" : undefined })));
  document.title = `${PAGES[name][0]} – RelayOrb`;
  try {
    data = await api("overview");
    const content = await PAGES[name][1]();
    if (mine !== turn) return;
    redraw($("#view"), content.flat().filter(Boolean));
    $("#view").dataset.page = name;
    problem("");
  } catch (error) {
    if (mine !== turn || !me) return;
    if ($("#view").dataset.page !== name) $("#view").replaceChildren(text("h1", PAGES[name][0]));
    problem(error.message);
  }
}

async function signedOut(message = "") {
  me = null;
  adminKey = "";
  play.running?.abort();
  Object.assign(play, { page: null, key: null, columns: [], picture: null, last: null });
  Object.keys(sessionStorage).filter((name) => name.startsWith("relayorb-playground")).forEach((name) => sessionStorage.removeItem(name));
  sessionStorage.removeItem("relayorb-admin");
  document.querySelectorAll("dialog").forEach((box) => box.remove());
  $("#app").hidden = true;
  $("#signin").hidden = false;
  $("#signin-problem").textContent = message;
  $("#signin-problem").hidden = !message;
  const ways = await fetch("/admin/api/sign-in").then((response) => response.json()).catch(() => ({ admin_key: true }));
  $("#signin-sso").hidden = !ways.sso;
  $("#signin-sso").textContent = ways.sso ? `Sign in with ${ways.sso}` : "";
  $("#signin-key").hidden = !ways.admin_key;
  $("#signin-none").hidden = Boolean(ways.sso || ways.admin_key);
  if (ways.admin_key) $("#admin-key").focus();
}
async function open(refused = "") {
  const headers = adminKey ? { authorization: "Bearer " + adminKey } : {};
  const response = await fetch("/admin/api/me", { headers }).catch(() => null);
  if (!response?.ok) {
    signedOut(!response ? "The gateway doesn't answer. Check that it's running." : refused);
    return;
  }
  me = await response.json();
  $("#who").textContent = me.operator ? "Signed in as admin" : me.name;
  $("#signin").hidden = true;
  $("#app").hidden = false;
  show();
}

function theme(value) {
  if (value) document.documentElement.dataset.theme = value;
  else delete document.documentElement.dataset.theme;
}
theme(localStorage.getItem("relayorb-theme") || "");
$("#theme").value = localStorage.getItem("relayorb-theme") || "";
$("#theme").addEventListener("change", (event) => { localStorage.setItem("relayorb-theme", event.target.value); theme(event.target.value); });
$("#menu").addEventListener("click", () => {
  const opened = $("#app > header").classList.toggle("open");
  $("#menu").setAttribute("aria-expanded", opened);
});
$("#signout").addEventListener("click", async () => {
  await api("session", "DELETE").catch(() => {});
  signedOut();
});
$("#signin-key").addEventListener("submit", (event) => {
  event.preventDefault();
  adminKey = $("#admin-key").value.trim();
  $("#admin-key").value = "";
  sessionStorage.setItem("relayorb-admin", adminKey);
  open("That admin key isn't right.");
});
addEventListener("hashchange", () => {
  // Someone opened a sign-in link in a tab that already showed the dashboard.
  if (/^#(link|error)=/.test(location.hash)) return start();
  $("#app > header").classList.remove("open");
  $("#menu").setAttribute("aria-expanded", "false");
  $("#content").focus({ preventScroll: true });
  scrollTo(0, 0);
  show();
});
// Stays current by itself, except while someone is filling something in.
setInterval(() => {
  const busy = document.querySelector("dialog[open], details[open]") || $("#view input[type=password]")?.value || $("#view").contains(document.activeElement);
  if (me && !document.hidden && !busy && current() !== "playground") show();
}, 15000);

async function start() {
  const [, kind, value] = location.hash.match(/^#(link|error)=(.*)$/) || [];
  if (kind) history.replaceState(null, "", "/admin");
  if (kind === "error") {
    signedOut(decodeURIComponent(value.replaceAll("+", " ")));
  } else if (kind === "link") {
    const response = await fetch("/admin/api/session", { method: "POST", body: JSON.stringify({ link: value }) }).catch(() => null);
    const answer = await response?.json().catch(() => ({}));
    adminKey = "";
    sessionStorage.removeItem("relayorb-admin");
    // A link from `relayorb dashboard` gives a key for this tab. The others set a cookie.
    if (answer?.key) {
      adminKey = answer.key;
      sessionStorage.setItem("relayorb-admin", adminKey);
    }
    if (response?.ok) open(); else signedOut(answer?.error?.message || "The gateway doesn't answer.");
  } else {
    open();
  }
}
start();
