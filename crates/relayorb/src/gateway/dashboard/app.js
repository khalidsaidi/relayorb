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
let hints = 0;
function field(label, name, props = {}, hint = "") {
  const control = el(props.options ? "select" : "input", { name, ...props, options: undefined });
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
      field("Requests at once", "parallel", { ...number, value: now.parallel_requests ?? "" }))),
  ];
}
const readLimits = (fields) => ({
  daily_budget_micros: micros(fields.daily), weekly_budget_micros: micros(fields.weekly),
  monthly_budget_micros: micros(fields.monthly), budget_micros: micros(fields.total),
  requests_per_minute: whole(fields.rpm), tokens_per_minute: whole(fields.tpm), parallel_requests: whole(fields.parallel),
});

const modelNames = () => [...Object.keys(data.pools), ...data.routes.map((route) => route.name)];
function modelFields(allowed, everything) {
  const all = !allowed || !allowed.length || allowed.includes("*");
  const names = modelNames();
  const kept = (allowed || []).filter((name) => name !== "*" && !names.includes(name));
  const list = el("div", { className: "checks", hidden: all }, [...names, ...kept].map((name) => {
    const pool = data.pools[name];
    const box = el("input", { type: "checkbox", name: "model", value: name, checked: !all && allowed.includes(name) });
    return el("label", {}, box, name, pool ? text("span", "group", "hint") : null);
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
  completed: ["Completed", "good", "The provider answered, and the cost is what it reported."],
  cached: ["From cache", "good", "Answered from memory at no cost."],
  pending: ["Running", "", "The most it can cost is held until the provider reports the real cost."],
  interrupted: ["Cut off", "warn", "The answer ended early. The cost is what the provider reported."],
  interrupted_estimate: ["Cut off, cost estimated", "warn", "The request ended before the provider reported its usage, so the cost is a high estimate. Correct it if you know the real cost."],
  completed_estimate: ["Completed, cost estimated", "warn", "The provider reported no usage, so the cost is a high estimate. Correct it if you know the real cost."],
  over_reservation: ["Cost more than held", "bad", "The provider reported more than the most this request should have cost."],
  unresolved: ["Batch running", "", "The most this batch can cost is held until it ends. Then the real cost replaces it."],
  reconciled: ["Corrected", "good", "Someone entered the real cost."],
  imported: ["Before the switch", "", "What was spent before the switch to RelayOrb."],
  over_budget: ["Refused, over budget", "bad", "The most it could cost didn't fit the budget. Nothing was sent."],
  rate_limited: ["Refused, too fast", "bad", "A speed limit was reached. Nothing was sent."],
  route_denied: ["Refused, model not allowed", "bad", "The key can't use this model. Nothing was sent."],
  unpriced_request: ["Refused, no price", "bad", "The cost couldn't be bounded, so nothing was sent."],
  unsupported_request: ["Refused, not supported", "bad", "The model can't do what the request asked for. The answer to the client says what."],
  invalid_json: ["Refused, not JSON", "bad", "The request's body wasn't valid JSON."],
  missing_model: ["Refused, no model", "bad", "The request didn't name a model."],
  setting_refused: ["Setting refused", "", "The model doesn't take temperature or top_p, so RelayOrb sent the request again without it. This attempt cost nothing."],
  provider_rejected: ["Provider refused", "bad", "The provider refused the request and charged nothing."],
  provider_error: ["Provider failed", "bad", "The provider answered with an error after it had started. The cost is what it reported."],
  upstream_error: ["Provider unreachable", "bad", "No connection to the provider. Nothing was charged."],
};
const outcome = (name) => {
  const [label, tone] = OUTCOMES[name] || [name.replaceAll("_", " "), ""];
  return text("span", label, tone);
};
const active = (key) => key.source === "config" || (!key.revoked_ms && !(key.expires_ms && key.expires_ms <= data.now_ms));
const top = (title, ...actions) => el("div", { className: "top" }, text("h1", title), el("div", { className: "actions" }, actions));
const admin = () => me.role === "admin";
const seesAll = () => me.role !== "member";
const leads = (team) => admin() || me.teams?.[team] === "lead";
const canMakeKeys = () => me.role !== "viewer";

function warnings() {
  const { routes, prices: { routes: priced, list } } = data;
  const names = (wanted) => routes.map((route) => route.name).filter((name) => wanted(priced[name] || {})).join(", ");
  const unpriced = names((price) => price.error), stale = names((price) => price.listing?.stale);
  const cooling = routes.filter((route) => route.cooling).map((route) => route.name).join(", ");
  const found = [
    unpriced && `These models have no known price, so they refuse requests: ${unpriced}.`,
    ...Object.entries(priced).filter(([, price]) => price.warning).map(([name, price]) => `${name}: ${price.warning}`),
    stale && `These prices were last checked more than two weeks ago: ${stale}.`,
    cooling && `These models failed just now and are tried last for a while: ${cooling}.`,
    list.error && `The last price update failed, so the last good prices are in use: ${list.error}`,
    ...(data.warnings || []),
  ].filter(Boolean);
  return found.length ? el("section", { className: "panel" }, text("h2", "Needs attention"), found.map((line) => text("p", line))) : null;
}

async function overviewPage() {
  const [usage, teams, users] = await Promise.all([api("usage?days=30&by=model"), api("teams"), api("users")]);
  const today = Math.floor(data.now_ms / DAY);
  const spent = (days) => usage.filter((row) => row.day > today - days).reduce((sum, row) => sum + row.spent_micros, 0);
  const candidates = [
    ...data.apps.filter(active).map((key) => ({ name: key.app, kind: "key", page: "keys", thing: key })),
    ...teams.map(({ team }) => ({ name: team.name, kind: "team", page: "teams", thing: team })),
    ...users.map((user) => ({ name: user.name, kind: "user", page: "users", thing: user })),
  ].map((row) => ({ ...row, budget: tightest(row.thing) })).filter((row) => row.budget)
    .sort((a, b) => b.budget.share - a.budget.share).slice(0, 6);
  const everything = data.whole && tightest({ limits: data.whole.limits, ...data.whole.totals });
  const first = !data.apps.length && !usage.length;
  return [
    top(`${usd(spent(1))} today, ${usd(spent(30))} in 30 days`, canMakeKeys() ? button("New key", () => keyForm(null), "primary") : null),
    warnings(),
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
  ];
}

const usageView = { days: 30, by: "model" };
async function usagePage() {
  const rows = await api(`usage?days=${usageView.days}&by=${usageView.by}`);
  const totals = new Map();
  for (const row of rows) {
    const sum = totals.get(row.name) || { requests: 0, input: 0, output: 0, spent: 0 };
    sum.requests += row.requests; sum.input += row.input_tokens; sum.output += row.output_tokens; sum.spent += row.spent_micros;
    totals.set(row.name, sum);
  }
  const all = [...totals].sort((a, b) => b[1].spent - a[1].spent);
  const pick = (label, name, options) => field(label, name, { options, value: String(usageView[name]), onchange: (event) => {
    usageView[name] = name === "days" ? Number(event.target.value) : event.target.value;
    show();
  } });
  const download = () => {
    const quote = (value) => `"${String(value).replace(/^([=+\-@])/, "'$1").replaceAll('"', '""')}"`;
    const lines = [["day", usageView.by, "requests", "input_tokens", "output_tokens", "cost_usd"].join(","),
      ...rows.map((row) => [new Date(row.day * DAY).toISOString().slice(0, 10), quote(row.name), row.requests, row.input_tokens, row.output_tokens, row.spent_micros / 1e6].join(","))];
    const link = el("a", { href: URL.createObjectURL(new Blob([lines.join("\n") + "\n"], { type: "text/csv" })), download: `relayorb-usage-by-${usageView.by}.csv` });
    link.click();
    URL.revokeObjectURL(link.href);
  };
  const names = { model: "Model", key: "Key", team: "Team", user: "User", provider: "Provider" };
  return [
    top("Usage",
      pick("Time", "days", [["7", "7 days"], ["30", "30 days"], ["90", "90 days"], ["365", "A year"]]),
      pick("Split by", "by", Object.entries(names)), button("Download CSV", download)),
    el("section", { className: "panel" }, chart(rows, usageView.days)),
    el("section", { className: "panel" }, table(
      [[names[usageView.by]], ["Requests", "num"], ["Tokens in", "num"], ["Tokens out", "num"], ["Spent", "num"]],
      all.map(([name, sum]) => [text("span", nameless(name), "name"), count(sum.requests), count(sum.input), count(sum.output), usd(sum.spent)]),
      "No requests in this time.")),
  ];
}

const requestView = { offset: 0, outcome: "", app: "" };
async function requestsPage() {
  const size = 50;
  const query = new URLSearchParams({ limit: size + 1, ...requestView });
  const rows = await api("requests?" + query);
  const change = (name) => (event) => { requestView[name] = event.target.value; requestView.offset = 0; show(); };
  const go = (by) => () => { requestView.offset = Math.max(0, requestView.offset + by); show(); };
  return [
    top("Requests",
      field("Key", "app", { options: [["", "All keys"], ...data.apps.map((key) => [key.app, key.app])], value: requestView.app, onchange: change("app") }),
      field("Result", "outcome", { options: [["", "All results"], ...Object.entries(OUTCOMES).map(([name, [label]]) => [name, label])], value: requestView.outcome, onchange: change("outcome") })),
    el("section", { className: "panel" },
      table([["Time"], ["Key"], ["Model"], ["Result"], ["Tokens in", "num"], ["Tokens out", "num"], ["Cost", "num"], [""]], rows.slice(0, size).map((row) => {
        const usage = row.usage;
        const input = usage ? usage.input + usage.cache_read + usage.cache_write + usage.cache_write_1h : null;
        return [when(row.started_ms), row.app, [row.route || "–", row.model && row.model !== row.route ? small(row.model) : null], outcome(row.outcome),
          [input === null ? "–" : count(input), usage?.cache_read ? small(`${count(usage.cache_read)} cached`) : null], usage ? count(usage.output) : "–",
          row.cost_micros !== null ? usd(row.cost_micros) : row.reserved_micros !== null ? `${usd(row.reserved_micros)} held` : "–",
          button("Details", () => requestDetails(row), "plain")];
      }), requestView.app || requestView.outcome ? "No request matches." : "No requests yet. Make a key and send one."),
      el("div", { className: "actions" },
        requestView.offset ? button("Newer", go(-size)) : null, rows.length > size ? button("Older", go(size)) : null)),
  ];
}
function requestDetails(row) {
  const facts = [
    ["Result", OUTCOMES[row.outcome]?.[2] || row.outcome], ["Time", when(row.started_ms)], ["Key", row.app], ["Team", row.team], ["User", row.user],
    ["Model", [row.provider, row.model].filter(Boolean).join(", ")], ["Route", row.route],
    ["Held at first", row.reserved_micros === null ? null : usd(row.reserved_micros)], ["Cost", row.cost_micros === null ? null : usd(row.cost_micros)],
    ["Tokens", row.usage && `${count(row.usage.input)} in, ${count(row.usage.cache_read)} from cache, ${count(row.usage.cache_write + row.usage.cache_write_1h)} to cache, ${count(row.usage.output)} out`],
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
  const box = dialog("Request", el("dl", {}, facts.map(([name, value]) => [text("dt", name), text("dd", String(value))])),
    el("div", { className: "end" }, correct || null, button("Close", () => box.close(), "primary")));
}

let keySearch = "";
function keysPage() {
  const mine = (key) => key.source === "key" && active(key) && (admin() || key.user === me.name || (key.team && leads(key.team)));
  const rows = data.apps.filter((key) => [key.app, key.team, key.user].some((value) => value?.toLowerCase().includes(keySearch)))
    .sort((a, b) => active(b) - active(a));
  const list = () => table([["Name"], ["Budget"], ["Limits"], ["Models"], [""]], rows.map((key) => {
    const state = key.source === "config" ? "From the config file" : key.revoked_ms ? "Revoked" : !active(key) ? "Expired" : key.expires_ms ? `Until ${when(key.expires_ms)}` : null;
    const allowed = key.allowed_routes.includes("*") ? "All" : key.allowed_routes.slice(0, 3).join(", ") + (key.allowed_routes.length > 3 ? ` and ${key.allowed_routes.length - 3} more` : "");
    const shares = [key.team && `Team ${key.team}`, key.user].filter(Boolean).join(", ");
    return [[text("span", key.app, "name"), shares ? small(shares) : null, state ? small(state) : null],
      gauges(key, key.team || key.user ? "Shares its team's or user's budget" : undefined),
      rates(key).map((line) => text("div", line)), allowed,
      mine(key) ? [button("Edit", () => keyForm(key), "plain"), admin() || !key.user || key.user === me.name ? button("New secret", () => rotate(key), "plain") : null,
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
async function keyForm(key) {
  const [teams, users] = await Promise.all([api("teams"), api("users")]);
  const none = [["", "None"]];
  const teamNames = teams.map(({ team }) => team.name);
  const userNames = admin() ? users.map((user) => user.name) : [me.name];
  const owner = key ? null : el("div", { className: "fields" },
    field("Name", "name", { required: true, pattern: "[A-Za-z0-9._\\-]{1,64}", autocomplete: "off", title: "Letters, digits, dots, dashes and underscores" }),
    field("Team", "team", { options: [...none, ...teamNames.map((name) => [name, name])], value: "" }, "Shares the team's limits"),
    field("User", "user", { options: [...(admin() || teamNames.some(leads) ? none : []), ...userNames.map((name) => [name, name])], value: admin() ? "" : me.name }, "Shares the person's limits"));
  form(key ? `Edit ${key.app}` : "New key", [
    owner,
    limitFields(key || (admin() ? { daily_budget_micros: 5e6, requests_per_minute: 60 } : {}), "The key stops before it passes any of these. Leave all empty to use only the limits of its team or user."),
    modelFields(key?.allowed_routes, "All models, also new ones"),
    el("details", {}, text("summary", "More settings"), el("div", { className: "fields" },
      field("Answer repeats from memory, seconds", "cache", { type: "number", min: 0, max: 86400, value: key?.cache_ttl_seconds || 0 }, "0 turns this off"),
      key ? null : field("Stop working after, days", "days", { type: "number", min: 1, placeholder: "Never" }))),
  ], key ? "Save changes" : "Make key", async (fields) => {
    const settings = { ...readLimits(fields), allowed_routes: readModels(fields, ["*"]), cache_ttl_seconds: Number(fields.cache.value) || 0 };
    if (key) {
      await api(`keys/${path(key.app)}`, "PATCH", settings);
      say(`Saved ${key.app}`);
      return null;
    }
    const days = whole(fields.days);
    const made = await api("keys", "POST", { name: fields.name.value, expires_ms: days ? Date.now() + days * DAY : null,
      settings: { ...settings, team: fields.team.value || null, user: fields.user.value || null } });
    return () => secret(`Key ${made.name}`, made.key, settings.allowed_routes);
  });
}
function rotate(key) {
  confirm(`Make a new secret for ${key.app}?`, "The old one stops working at once. Limits and spending stay as they are.", "Make new secret", async () => {
    const made = await api(`keys/${path(key.app)}/rotate`, "POST");
    return () => secret(`New secret for ${made.name}`, made.key, key.allowed_routes);
  });
}
function secret(title, key, allowed) {
  const base = location.origin;
  const model = allowed.find((name) => !name.endsWith("*")) || modelNames().find((name) => !name.endsWith("*")) || "MODEL";
  const box = dialog(title,
    text("p", "Copy the key now. RelayOrb keeps only a fingerprint of it, so nobody can see it again."), copyable("Key", key),
    el("details", {}, text("summary", "How to use it"), el("div", { className: "panel" },
      copyable("Claude Code", `ANTHROPIC_BASE_URL=${base} ANTHROPIC_AUTH_TOKEN=${key} claude`),
      copyable("Codex", `CODEX_API_KEY=${key} codex -c 'openai_base_url="${base}/v1"'`),
      copyable("OpenAI SDKs", `OPENAI_BASE_URL=${base}/v1 OPENAI_API_KEY=${key}`),
      copyable("curl", `curl ${base}/v1/chat/completions -H "Authorization: Bearer ${key}" \\\n  -d '{"model":"${model}","messages":[{"role":"user","content":"Hello"}]}'`))),
    el("div", { className: "end" }, button("Done", () => box.close(), "primary")));
}

async function teamsPage() {
  const teams = await api("teams");
  return [
    top("Teams", admin() ? button("New team", () => teamForm(null), "primary") : null),
    el("section", { className: "panel" }, table([["Name"], ["Budget"], ["Limits"], ["Members"], [""]], teams.map(({ team, members }) => [
      [text("span", team.name, "name"), team.allowed_routes?.length ? small(team.allowed_routes.join(", ")) : null],
      gauges(team), rates(team).map((line) => text("div", line)),
      members.length ? members.map((member) => text("div", member.name + (member.role === "lead" ? " (lead)" : ""))) : "Nobody",
      [leads(team.name) ? button("Members", () => membersForm(team.name), "plain") : null, admin() ? [button("Edit", () => teamForm(team), "plain"),
        button("Remove", () => confirm(`Remove team ${team.name}?`, "Its keys stop working for good. Its members stay, and its spending stays in the records.", "Remove team",
          async () => { await api(`teams/${path(team.name)}`, "DELETE"); say(`Removed ${team.name}`); }), "plain danger")] : null],
    ]), admin() ? "No teams yet. A team's keys share its budget, and its leads manage its keys and members." : "You aren't in a team."),
    teams.length ? gaugeKey() : null),
  ];
}
function teamForm(team) {
  form(team ? `Edit ${team.name}` : "New team", [
    team ? null : field("Name", "name", { required: true, pattern: "[A-Za-z0-9._\\-]{1,64}", autocomplete: "off", title: "Letters, digits, dots, dashes and underscores" }),
    limitFields(team?.limits || {}, "All keys of the team together stay within these."), modelFields(team?.allowed_routes, "All models"),
  ], team ? "Save changes" : "Add team", async (fields) => {
    const name = team?.name || fields.name.value;
    await api(`teams/${path(name)}`, "PUT", { limits: readLimits(fields), allowed_routes: readModels(fields, []) });
    say(`Saved ${name}`);
  });
}
async function membersForm(name) {
  const members = (await api("teams")).find(({ team }) => team.name === name)?.members || [];
  const act = (work) => async () => { try { await work(); box.close(); membersForm(name); } catch (error) { wrong.textContent = error.message; wrong.hidden = false; } };
  const wrong = el("p", { className: "problem", role: "alert", hidden: true });
  const who = field("Person", "who", { type: "email", autocomplete: "off", required: true }, admin() ? "" : "An admin adds people to the gateway first.");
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
    el("section", { className: "panel" }, table([["Name"], ["Role"], ["Budget"], ["Teams"], [""]], users.map((user) => [
      [text("span", user.name, "name"), user.disabled ? el("small", { textContent: "Access is off", className: "bad" }) : null], ROLES[user.role],
      [gauges(user), rates(user).map((line) => small(line))],
      Object.entries(user.teams || {}).map(([team, role]) => text("div", team + (role === "lead" ? " (lead)" : ""))),
      admin() ? [button("Edit", () => userForm(user), "plain"), user.disabled ? null : button("Sign-in link", () => linkFor(user.name), "plain"),
        button("Remove", () => confirm(`Remove ${user.name}?`, "Their keys and sessions stop working for good. Their spending stays in the records.", "Remove user",
          async () => { await api(`users/${path(user.name)}`, "DELETE"); say(`Removed ${user.name}`); }), "plain danger")] : null,
    ]), "No users yet. Add people to give them their own budget, keys and sign-in."),
    users.length ? gaugeKey() : null),
  ];
}
function userForm(user) {
  form(user ? `Edit ${user.name}` : "Add user", [
    el("div", { className: "fields" },
      user ? null : field("Email address", "name", { required: true, autocomplete: "off", maxLength: 128 }),
      field("Role", "role", { options: Object.entries(ROLES), value: user?.role || "member" }, "Members see and manage their own keys. Viewers see everything. Admins change everything."),
      user ? field("Access", "access", { options: [["on", "On"], ["off", "Off"]], value: user.disabled ? "off" : "on" }, "Off stops their keys and signs them out") : null),
    limitFields(user?.limits || {}, "All keys of this person together stay within these."), modelFields(user?.allowed_routes, "All models"),
  ], user ? "Save changes" : "Add user", async (fields) => {
    const name = user?.name || fields.name.value.trim().toLowerCase();
    await api(`users/${path(name)}`, "PUT", { role: fields.role.value, limits: readLimits(fields), allowed_routes: readModels(fields, []),
      teams: user?.teams || {}, disabled: fields.access?.value === "off",
      ...(user && { was: { role: user.role, limits: user.limits || {}, allowed_routes: user.allowed_routes || [], teams: user.teams || {}, disabled: !!user.disabled } }) });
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
    return [usd(price.prices[name]), price.prices[extra] !== undefined ? small(`${usd(price.prices[extra])} cached`) : null,
      long ? small(`${usd(long[name])} above ${count(long.above_input_tokens)}`) : null];
  };
  const from = ({ listing }) => {
    if (!listing) return "Set by hand";
    const age = listing.age_days === 0 ? "today" : listing.age_days === 1 ? "yesterday" : `${listing.age_days} days ago`;
    return [el("a", { href: listing.source, target: "_blank", rel: "noreferrer", textContent: "Provider's price page" }), small(`Checked ${age}`)];
  };
  const change = (kind, name, edit) => [button("Edit", edit, "plain"),
    button("Remove", () => confirm(`Remove ${name}?`, "Requests for it are refused from now on.", "Remove", async () => { await api(`${kind}/${path(name)}`, "DELETE"); say(`Removed ${name}`); }), "plain danger")];
  const groups = Object.entries(pools);
  return [
    top("Models", admin() ? [button("New group", () => poolForm(null)), button("Add model", () => routeForm(null), "primary")] : null),
    el("section", { className: "panel" }, table([["Name"], ["Provider"], ["In, per million", "num"], ["Out, per million", "num"], ["Price"], [""]], routes.map((route) => {
      const price = priced[route.name] || {};
      const actions = admin() ? (route.managed ? change("routes", route.name, () => routeForm(route)) : text("span", "In the config file", "hint")) : null;
      const name = [text("span", route.name, "name"), route.model === route.name ? null : small(route.model),
        route.fallbacks?.length ? small(`then ${route.fallbacks.join(", ")}`) : null, route.cooling ? el("small", { className: "warn", textContent: "Failed just now" }) : null];
      if (route.stands_for !== null) return [name, route.provider, "–", "–", `${plural(route.stands_for, "model")} from the price list`, actions];
      if (!price.prices) return [name, route.provider, "–", "–", text("span", price.error || "Not loaded yet", "bad"), actions];
      return [name, route.provider, perMillion(price, "input_micros_per_million", "cache_read_micros_per_million"), perMillion(price, "output_micros_per_million"), from(price), actions];
    }), "No models yet."),
    text("p", list.refreshes ? `Prices update every day. This list is from ${list.published.slice(0, 10)}.` : "Daily price updates are off.", "hint")),
    groups.length ? el("section", { className: "panel" }, text("h2", "Groups"),
      text("p", "Requests for a group are spread over its models by weight, and move on when one fails.", "hint"),
      table([["Name"], ["Models and weights"], ["If all fail"], [""]], groups.map(([name, pool]) => [text("span", name, "name"),
        Object.entries(pool.routes).map(([route, weight]) => text("div", `${route}, ${weight}`)), (pool.fallbacks || []).join(", ") || "–",
        admin() ? (data.managed_pools?.includes(name) ? change("pools", name, () => poolForm(name)) : text("span", "In the config file", "hint")) : null]), "")) : null,
  ];
}
async function routeForm(route) {
  const providers = await api("providers");
  const now = route?.settings || { provider: providers.find((one) => one.ready)?.name || providers[0].name };
  const others = singleModels().filter((name) => name !== route?.name);
  const price = now.prices || {};
  const known = el("datalist", { id: "known-models" });
  const provider = field("Provider", "provider", { value: now.provider, options: providers.map((one) => [one.name, one.title + (one.ready ? "" : " (no key found)")]) });
  const key = field("Variable with the key", "key_env", { value: now.key_env || "", autocomplete: "off" }, " ");
  const chosen = () => providers.find((one) => one.name === $("select", provider).value);
  const follow = () => {
    known.replaceChildren(...chosen().models.map((name) => el("option", { value: name })));
    $("input", key).placeholder = chosen().key_env || "None";
    $(".hint", key).textContent = chosen().ready ? "Leave empty to use the one that is set." : "Set it where the gateway runs. The dashboard never asks for keys.";
  };
  $("select", provider).addEventListener("change", follow);
  follow();
  const number = (value) => ({ type: "number", min: 0, step: "any", value: value ?? "" });
  form(route ? `Edit ${route.name}` : "Add model", [
    el("div", { className: "fields" }, provider, field("Model", "model", { required: true, value: now.model || "", list: null, autocomplete: "off" }, "As the provider names it"), known,
      route ? null : field("Name for clients", "name", { placeholder: "Same as the model", autocomplete: "off" })),
    el("details", { open: Boolean(route) }, text("summary", "More settings"), el("div", { className: "fields" }, key,
      field("Address", "base_url", { type: "url", value: now.base_url || "", placeholder: "The provider's own" }, "For Azure, your own servers and proxies"),
      field("Region", "region", { value: now.region || "" }, "For Bedrock and Vertex"), field("Project", "project", { value: now.project || "" }, "For Vertex"),
      field("Same price as", "price_as", { value: now.price_as || "" }, "For Azure deployments: the model behind it"),
      field("Longest prompt, tokens", "context", number(now.context_tokens)), field("Longest answer, tokens", "output", number(now.max_output_tokens)),
      field("Price in, $ per million", "price_in", number(price.input_micros_per_million === undefined ? "" : price.input_micros_per_million / 1e6), "Empty uses the price list"),
      field("Price out, $ per million", "price_out", number(price.output_micros_per_million === undefined ? "" : price.output_micros_per_million / 1e6)),
      field("Retries", "retries", { type: "number", min: 0, max: 5, value: now.retries ?? 1 })),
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
    const settings = { ...now, provider: fields.provider.value, model: fields.model.value.trim(),
      key_env: fields.key_env.value.trim() || null, base_url: fields.base_url.value.trim() || null, region: fields.region.value.trim() || null,
      project: fields.project.value.trim() || null, price_as: fields.price_as.value.trim() || null, context_tokens: whole(fields.context), max_output_tokens: whole(fields.output),
      retries: Number(fields.retries.value), fallbacks: picked("fallback").map(([model]) => model), prices: Object.keys(prices).length ? prices : null };
    await api(`routes/${path(name)}`, "PUT", settings);
    say(`Saved ${name}`);
  });
  $("dialog [name=model]").setAttribute("list", "known-models");
}
function poolForm(name) {
  const pool = name ? data.pools[name] : { routes: {}, fallbacks: [] };
  const models = singleModels();
  form(name ? `Edit ${name}` : "New group", [
    name ? null : field("Name", "name", { required: true, autocomplete: "off" }),
    picker("Share of requests", "weight", Object.entries(pool.routes), models, "Models with twice the number get twice the requests.", true),
    picker("If all of them fail, try", "fallback", (pool.fallbacks || []).map((model) => [model]), models),
  ], name ? "Save changes" : "Add group", async (fields) => {
    const routes = Object.fromEntries(picked("weight"));
    if (!Object.keys(routes).length) throw new Error("Add at least one model.");
    const title = name || fields.name.value.trim();
    await api(`pools/${path(title)}`, "PUT", { routes, fallbacks: picked("fallback").map(([model]) => model) });
    say(`Saved ${title}`);
  });
}

async function settingsPage() {
  const settings = await api("settings");
  const whole = { limits: data.whole.limits, ...data.whole.totals };
  const facts = (rows) => el("dl", {}, rows.filter(([, value]) => value !== null && value !== undefined).map(([name, value]) => [text("dt", name), el("dd", {}, value)]));
  return [
    top("Settings"),
    el("section", { className: "panel" },
      el("div", { className: "top" }, text("h2", "Limits on the whole gateway"), admin() ? button("Change limits", () => form("Limits on the whole gateway",
        limitFields(whole.limits, "Everything that goes through the gateway together stays within these."), "Save limits",
        async (fields) => { await api("limits", "PUT", { limits: readLimits(fields) }); say("Limits saved"); })) : null),
      budgets(whole).length ? budgets(whole).map((budget) => gauge(budget, true)) : text("p", `No budget for everything together. ${usd(whole.spent_micros)} spent so far.`),
      rates(whole).map((line) => text("p", line)), budgets(whole).length ? gaugeKey() : null),
    el("section", { className: "panel" },
      el("div", { className: "top" }, text("h2", "Logging and alerts"), admin() && settings.logging.length ? button("Send a test", testLogging) : null),
      table([["Goes to"], ["Delivered", "num"], ["Waiting", "num"], ["Lost", "num"]], settings.logging.map((sink) => [
        [text("span", sink.name, "name"), sink.serves ? small(`Read from ${sink.serves}`) : sink.alerts ? small("Alerts") : small("Requests")],
        sink.sent === undefined ? "–" : count(sink.sent), sink.waiting === undefined ? "–" : count(sink.waiting),
        sink.lost === undefined ? "–" : text("span", count(sink.lost), sink.lost ? "bad" : "")]),
      "Nothing is sent anywhere. Set logging in the config file for Prometheus, OpenTelemetry, Langfuse, webhooks, Datadog (beta) or Slack (beta)."),
      text("p", settings.prompts_logged ? "Prompts and answers go to the services that can hold them." : "Prompts and answers are never logged.", "hint")),
    el("section", { className: "panel" }, text("h2", "This gateway"), facts([
      ["Version", data.version], ["Records", settings.database],
      ["Sign-in", settings.sso ? `${settings.sso.name}, ${settings.sso.issuer}` : "Admin key and sign-in links"],
      ["Models", `${count(data.routes.length)} set up`],
    ])),
  ];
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

const ACTIONS = { add: "added", change: "changed", remove: "removed", revoke: "revoked", rotate: "made a new secret for", link: "made a sign-in link for", start: "signed in", end: "signed out", reconcile: "corrected the cost of" };
const auditView = { before: [] };
async function auditPage() {
  const last = auditView.before.at(-1);
  const rows = await api("audit?limit=50" + (last ? `&before_ms=${last}` : ""));
  const say = (row) => {
    const [kind, action] = row.action.split(".");
    if (kind === "session") return ACTIONS[action];
    if (kind === "limits") return "changed the limits on the whole gateway";
    if (kind === "import") return `imported ${row.target}`;
    const what = { route: "model", pool: "group" }[kind] || kind;
    return `${ACTIONS[action] || action} ${what} ${row.target}`;
  };
  return [
    top("Audit log"),
    el("section", { className: "panel" }, table([["Time"], ["Who"], ["What"], [""]], rows.map((row) => [when(row.at_ms), text("span", row.actor, "name"), say(row),
      button("Details", () => { const box = dialog("Change", el("dl", {}, text("dt", "Who"), text("dd", row.actor), text("dt", "What"), text("dd", say(row)), text("dt", "Time"), text("dd", when(row.at_ms))),
        copyable("Values", JSON.stringify(row.detail, null, 2)), el("div", { className: "end" }, button("Close", () => box.close(), "primary"))); }, "plain")]), "Nothing has been changed yet."),
    el("div", { className: "actions" }, last ? button("Newer", () => { auditView.before.pop(); show(); }) : null,
      rows.length === 50 ? button("Older", () => { auditView.before.push(rows.at(-1).at_ms); show(); }) : null)),
  ];
}

// ---------------------------------------------------------------- moving around

const PAGES = {
  overview: ["Overview", overviewPage], usage: ["Usage", usagePage], requests: ["Requests", requestsPage], keys: ["Keys", keysPage],
  teams: ["Teams", teamsPage], users: ["Users", usersPage, seesAll], models: ["Models", modelsPage],
  settings: ["Settings", settingsPage, seesAll], audit: ["Audit log", auditPage, seesAll],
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
  $("#who").textContent = me.operator ? "Signed in with the admin key" : me.name;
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
  if (!me.operator) await api("session", "DELETE").catch(() => {});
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
  const busy = document.querySelector("dialog[open], details[open]") || $("#view").contains(document.activeElement);
  if (me && !document.hidden && !busy) show();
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
    if (response?.ok) open(); else signedOut(answer?.error?.message || "The gateway doesn't answer.");
  } else {
    open();
  }
}
start();
