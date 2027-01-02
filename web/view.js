// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// What the main page shows, made from what the servers said. Nothing here asks a server anything:
// a button says in `data-do` what it is for, and app.js does it.
"use strict";

// An element, with attributes, and what is in it. Text stays text, whoever wrote it.
function h(tag, attributes, ...inside) {
  const at = document.createElement(tag);
  for (const [name, value] of Object.entries(attributes || {})) {
    if (value === undefined || value === null || value === false) continue;
    at.setAttribute(name, value === true ? "" : value);
  }
  at.append(...inside.flat(Infinity).filter((x) => x !== null && x !== undefined && x !== false && x !== ""));
  return at;
}

// Make what is in `old` as what is in `now`, and keep the elements that are in both: the focus, a
// scrolled list and a tab's page outlive a refresh. `data-key` tells apart those of one kind.
function patch(old, now) {
  const same = (a, b) => a.nodeType === b.nodeType && a.nodeName === b.nodeName && a.dataset?.key === b.dataset?.key;
  const wanted = [...now.childNodes];
  wanted.forEach((to, i) => {
    let from = old.childNodes[i];
    if (!from) return void old.append(to);
    if (!same(from, to)) {
      const later = [...old.childNodes].slice(i + 1).find((x) => to.dataset?.key && same(x, to));
      if (!later) return void old.insertBefore(to, from);
      // What is before it is gone, or comes later and is made again.
      while (old.childNodes[i] !== later) old.childNodes[i].remove();
      from = later;
    }
    if (from.nodeType === Node.TEXT_NODE) {
      if (from.data !== to.data) from.data = to.data;
      return;
    }
    // A tab's page loads again only if it is to be another one. Its classes it changes itself, to expand.
    if (from.nodeName === "IFRAME") {
      const src = to.getAttribute("src");
      const at = from.dataset.at || from.getAttribute("src");
      // Within the same page, so that what it holds stays and Back does not count it twice.
      if (at !== src && at.split("#")[0] === src.split("#")[0]) from.contentWindow.location.replace(src);
      else if (at !== src) from.setAttribute("src", src);
      from.dataset.at = src;
      return;
    }
    for (const { name } of [...from.attributes]) if (!to.hasAttribute(name) && name !== "style") from.removeAttribute(name);
    for (const { name, value } of to.attributes) if (from.getAttribute(name) !== value) from.setAttribute(name, value);
    if (from.type === "checkbox") from.checked = to.hasAttribute("checked");
    patch(from, to);
  });
  while (old.childNodes.length > wanted.length) old.lastChild.remove();
  // The page's policy has no inline styles, so how full a meter is comes by script.
  if (old.id) for (const bar of old.querySelectorAll("[data-full]")) bar.style.width = `${bar.dataset.full}%`;
}

// The same for a drawing.
function s(tag, attributes) {
  const at = document.createElementNS("http://www.w3.org/2000/svg", tag);
  for (const [name, value] of Object.entries(attributes)) at.setAttribute(name, value);
  return at;
}

const link = (to, ...inside) => h("a", { href: to, class: "font-medium" }, ...inside);
const button = (label, glyph, classes, attributes) => h("button", { type: "button", class: `btn ${classes || ""}`, ...attributes }, glyph && icon(glyph), label);
const stateOf = (state, word) => h("span", { class: "state", "data-state": state }, h("span", { class: "alert" }, icon("alert")), word);
const panel = (title, ...inside) => h("section", { class: "panel" }, h("h2", { class: "panel-title" }, title), ...inside);
const many = (n, one) => `${n} ${one}${n === 1 ? "" : "s"}`;
const sizeOf = (memory) => memory.replace(/G(iB|B)?$/, " GB").replace(/M(iB|B)?$/, " MB").replace(/^\d+$/, "$& MB");
const bytesOf = (memory) => {
  const [, number, unit] = /^\s*(\d+)\s*([gm]?)/i.exec(memory || "") || [];
  return number ? number * (unit.toLowerCase() === "g" ? 2 ** 30 : 2 ** 20) : 0;
};
const percent = (part, whole) => (whole ? Math.min(100, Math.round((part / whole) * 100)) : 0);

function meter(part, whole, classes = "") {
  const full = percent(part, whole);
  return h("div", { class: `meter ${classes}` }, h("i", { class: full >= 90 && "nearly", "data-full": full }));
}
const small = (part, whole, words) => h("div", { class: "flex items-center gap-2" }, meter(part, whole, "w-16"), h("span", null, words));
// What a VM uses of its own memory, as its guest says, and what it takes of the Mac: that is the
// guest's and what it takes to run it, so it can be more than the VM has.
function memoryOf({ usage, memory }) {
  const used = (usage?.in_use_mib ?? 0) * 2 ** 20;
  return { used, known: used > 0, whole: bytesOf(memory), words: used ? `${gb(used)} of ${sizeOf(memory)}` : "", mac: usage ? gb(usage.held_mib * 2 ** 20) : "" };
}
const gauge = (title, part, whole, words) => h("div", { class: "grid content-start gap-1" }, h("p", { class: "flex justify-between" }, h("span", { class: "text-muted" }, title), h("span", { class: "font-semibold" }, whole ? `${percent(part, whole)}%` : "—")), meter(part, whole), h("p", { class: "hint" }, words));

const table = (heads, rows) => h("div", { class: "overflow-x-auto" }, h("table", { class: "table" }, h("thead", null, h("tr", null, heads.map((head) => h("th", { scope: "col" }, head)))), h("tbody", null, rows)));
const row = (key, cells, attributes) => h("tr", { "data-key": key, ...attributes }, cells.map((cell) => h("td", null, cell)));
const facts = (pairs) => h("dl", { class: "grid grid-cols-[6rem_minmax(0,1fr)] gap-x-4 gap-y-2 p-4 text-help" }, pairs.filter(([, value]) => value).map(([name, value]) => [h("dt", { class: "text-muted" }, name), h("dd", { class: "wrap-anywhere" }, value)]));

// The head of a page: what it is about, what can be done, and its tabs.
function head({ glyph, title, state, actions, tabs, tab, to }) {
  return h("div", { class: "shrink-0 border-b border-line bg-surface px-4 pt-3" },
    h("div", { class: "flex min-h-8 flex-wrap items-center gap-x-3 gap-y-2" }, typeof glyph === "string" ? icon(glyph, "size-5 text-muted") : glyph, h("h1", { class: "text-heading wrap-anywhere" }, title), h("div", { class: "text-help" }, state), h("div", { class: "ml-auto flex flex-wrap gap-2" }, actions)),
    h("nav", { class: "mt-2 flex overflow-x-auto overflow-y-hidden", "aria-label": "Tabs" }, tabs.map(([id, name]) => h("a", { class: "tab", href: to(id), "aria-current": id === tab && "page" }, name))));
}
const scroll = (key, ...inside) => h("div", { class: "min-h-0 flex-1 overflow-y-auto p-4", "data-key": key }, h("div", { class: "grid grid-cols-1 gap-4" }, ...inside));

// What a VM is doing: [state, word, more]. What was asked of it here goes first.
function doing(site, vm) {
  const busy = site.busy.get(vm.id);
  if (busy) return ["busy", busy];
  const state = vm.problem ? "error" : vm.state;
  if (vm.template && state === "stopped") return [state, "Template"];
  return [state, ...STATES[state]];
}
// What may be done to a VM, by what it is doing and by the key.
const canUse = (vm) => vm.id && may(vm.role, "operator");
const canMake = (vm) => may(vm.role, "administrator");
const canClone = (vm) => vm.id && canMake(vm) && vm.state === "stopped";
const canSuspend = (vm) => canUse(vm) && vm.state === "running";
const isUp = (vm) => !vm.problem && vm.state !== "stopped" && vm.state !== "suspended";
const canStart = (vm) => canUse(vm) && !vm.problem && !vm.template && !isUp(vm);
const canStop = (vm) => canUse(vm) && (vm.state === "running" || vm.state === "paused-disk-full");
const canForce = (vm) => canUse(vm) && isUp(vm) && vm.state !== "parked";
const others = (vm) => (vm.more_addresses || []).filter(Boolean);
const reached = (vm) => [vm.ssh_port ? `SSH port ${vm.ssh_port}` : vm.address, ...others(vm)].filter(Boolean);

// Everything about one VM that a row, the tree or a button needs to name it.
const named = (site, vm) => `${site.id}/${vm.id || `~${vm.name}`}`;
const pageOf = (site, vm, tab = "summary") => `#vm/${encodeURIComponent(site.id)}/${encodeURIComponent(vm.id || `~${vm.name}`)}/${tab}`;
const serverPage = (site, tab = "summary") => `#server/${encodeURIComponent(site.id)}/${tab}`;

// Has the menu of the VM on the right button.
const menuOf = (site, vm) => (vm.id ? { "data-menu": "", "data-vm": named(site, vm) } : {});

const byName = (a, b) => a.localeCompare(b, undefined, { sensitivity: "base" });
const foldersOf = (vms) => [...new Set(vms.map((vm) => vm.folder).filter(Boolean))].sort(byName);
const tagsOf = (vms) => [...new Set(vms.flatMap((vm) => vm.tags || []))].sort(byName);
const chips = (tags) => h("span", { class: "flex flex-wrap gap-1" }, tags.map((tag) => h("span", { class: "rounded-control bg-selected px-2 text-help text-ink" }, tag)));

function tree(sites, route, find, shut) {
  const has = (text) => text.toLowerCase().includes(find);
  const found = (vm) => [vm.name, vm.folder || "", ...(vm.tags || [])].some(has);
  const node = (key, indent, here, to, inside, { before, ...more } = {}) => h("div", { class: `node ${indent}`, "data-key": key, ...more }, before, h("a", { href: to, "aria-current": here && "page" }, inside));
  const out = [node("all", "pl-2", route.kind === "all", "#all/overview", [icon("all"), "All servers"])];
  for (const site of sites) {
    const vms = site.vms.filter((vm) => found(vm) || has(site.name));
    if (find && !vms.length && !has(site.name)) continue;
    const closed = shut.has(site.id) && !find;
    const turn = h("button", { type: "button", class: "grid h-full w-8 cursor-pointer place-items-center text-muted", "data-do": "fold", "data-site": site.id, "aria-expanded": String(!closed), "aria-label": `VMs of ${site.name}` }, icon(closed ? "right" : "down"));
    out.push(node(`s ${site.id}`, "", route.kind === "server" && route.site === site.id, serverPage(site), [icon("server", site.offline ? "text-danger" : ""), h("span", { class: "truncate" }, site.name), site.offline && h("span", { class: "ml-auto text-danger" }, "Offline")], { before: turn }));
    if (closed) continue;
    const one = (vm, indent) => {
      const [state, word] = doing(site, vm);
      const mark = h("span", { class: `state ml-auto ${site.offline ? "opacity-50" : ""}`, "data-state": state, title: word }, h("span", { class: "alert" }, icon("alert")), h("span", { class: "sr-only" }, word));
      out.push(node(`v ${named(site, vm)} ${vm.name}`, indent, route.kind === "vm" && route.site === site.id && route.vm === (vm.id || `~${vm.name}`), pageOf(site, vm), [logo(vm.system), h("span", { class: "truncate", title: [vm.name, vm.system].filter(Boolean).join(" · ") }, vm.name), mark], menuOf(site, vm)));
    };
    for (const folder of foldersOf(vms)) {
      const inside = vms.filter((vm) => vm.folder === folder);
      const key = `${site.id}/${folder}`;
      const closed = shut.has(key) && !find;
      out.push(h("button", { type: "button", class: "node cursor-pointer gap-2 pl-8 text-left", "data-key": `f ${key}`, "data-do": "fold", "data-site": key, "aria-expanded": String(!closed) }, h("span", { class: "grid w-5 shrink-0 place-items-center text-muted" }, icon(closed ? "right" : "down")), h("span", { class: "truncate" }, folder), h("span", { class: "ml-auto pr-2 text-muted" }, String(inside.length))));
      if (!closed) for (const vm of inside) one(vm, "pl-16");
    }
    for (const vm of vms) if (!vm.folder) one(vm, "pl-11");
  }
  if (find && out.length === 1) out.push(h("p", { class: "hint px-2 py-3" }, "Nothing has that name, folder or tag."));
  return h("div", null, out);
}

// VMs in a table. With `picked`, they can be picked, to start or stop several.
function vmTable(list, { picked, withServer } = {}) {
  const pickable = list.filter(([, vm]) => canUse(vm));
  const all = picked && h("input", { type: "checkbox", class: "check block", "data-do": "pick-all", "aria-label": "Pick all the VMs", checked: pickable.length > 0 && pickable.every(([site, vm]) => picked.has(named(site, vm))) });
  return table([...(picked ? [all] : []), "Name", "State", ...(withServer ? ["Server"] : []), "System", "CPU of the Mac", "Memory", "Network", h("span", { class: "sr-only" }, "Actions")], list.map(([site, vm]) => {
    const key = named(site, vm);
    const [state, word, more] = doing(site, vm);
    const wrong = site.failed.get(vm.id) || vm.problem;
    const memory = memoryOf(vm);
    return row(`${key} ${vm.name}`, [
      ...(picked ? [h("input", { type: "checkbox", class: "check block", "data-do": "pick", "data-vm": key, "aria-label": `Pick ${vm.name}`, disabled: !canUse(vm), checked: picked.has(key) })] : []),
      [h("div", { class: "flex items-center gap-2" }, logo(vm.system), link(pageOf(site, vm), vm.name)), (vm.folder || vm.tags?.length > 0) && h("div", { class: "mt-1 flex flex-wrap items-center gap-2" }, vm.folder && h("span", { class: "text-muted" }, vm.folder), vm.tags?.length > 0 && chips(vm.tags)), wrong && h("p", { class: "problem max-w-md" }, wrong)],
      [stateOf(state, word), more && h("p", { class: "hint" }, more)],
      ...(withServer ? [link(serverPage(site), site.name)] : []),
      vm.system || "—",
      vm.usage ? small(vm.usage.cpu_permille, 1000, `${Math.round(vm.usage.cpu_permille / 10)}%`) : vm.cpus ? h("span", { class: "text-muted" }, many(vm.cpus, "CPU")) : "",
      memory.known && memory.whole ? small(memory.used, memory.whole, memory.words) : vm.usage ? `${memory.mac} of the Mac` : vm.memory ? h("span", { class: "text-muted" }, sizeOf(vm.memory)) : "",
      reached(vm).map((at) => h("div", null, at)),
      vm.id ? h("div", { class: "pinned text-right" }, button("", "more", "btn-plain btn-icon", { "data-do": "menu", "data-vm": key, "aria-label": `Actions for ${vm.name}`, "aria-haspopup": "true", title: "Actions" })) : "",
    ], { "aria-selected": picked && String(picked.has(key)), ...menuOf(site, vm) });
  }));
}

function vmsTab(all, picked, withServer, newOn, only) {
  const tags = tagsOf(all.map(([, vm]) => vm));
  const on = tags.filter((tag) => only.has(tag));
  const list = all.filter(([, vm]) => on.every((tag) => vm.tags?.includes(tag)));
  const some = list.filter(([site, vm]) => picked.has(named(site, vm)));
  const usable = list.some(([, vm]) => canUse(vm));
  return h("section", { class: "panel" },
    (usable || newOn) && h("div", { class: "flex flex-wrap items-center gap-2 border-b border-line p-2" },
      newOn && button("New VM…", "plus", "", { "data-do": "new", "data-site": newOn }),
      button("Start", "play", "", { "data-do": "start-picked", disabled: !some.some(([, vm]) => canStart(vm)) }),
      button("Stop", "stop", "", { "data-do": "stop-picked", disabled: !some.some(([, vm]) => canStop(vm)) }),
      button("Suspend", "pause", "", { "data-do": "suspend-picked", disabled: !some.some(([, vm]) => canSuspend(vm)) }),
      h("span", { class: "hint ml-2", role: "status" }, some.length ? `${some.length} picked` : "None picked")),
    tags.length > 0 && h("div", { class: "flex flex-wrap items-center gap-2 border-b border-line p-2", role: "group", "aria-label": "Only VMs with these tags" }, h("span", { class: "hint mr-1" }, "Tags"), tags.map((tag) => h("button", { type: "button", class: `btn ${on.includes(tag) ? "bg-selected" : ""}`, "data-key": tag, "data-do": "only", "data-tag": tag, "aria-pressed": String(on.includes(tag)) }, on.includes(tag) && icon("check"), tag))),
    list.length ? vmTable(list, { picked: usable && picked, withServer }) : h("p", { class: "p-4 text-muted" }, "There are no VMs."));
}

const offlineNote = (site) => h("div", { class: "banner flex flex-wrap items-center gap-3", role: "status", "data-key": `off ${site.id}` }, icon("alert", "text-warning"), h("span", { class: "min-w-0 flex-1 wrap-anywhere" }, h("b", { class: "font-semibold" }, site.name), ` is not up to date. ${site.offline}`), button("Try Again", "", "", { "data-do": "again", "data-site": site.id }));
const loading = (key) => scroll(key, h("div", { class: "panel grid gap-3 p-4", role: "status", "aria-label": "Loading" }, [1, 2, 3].map(() => h("span", { class: "h-6 animate-pulse rounded-control bg-selected" }))));

// What the VMs of a server take of it, as far as it has said.
function used(site) {
  const of = (f) => site.vms.reduce((sum, vm) => sum + (vm.usage ? f(vm.usage) : 0), 0);
  return { cpu: of((u) => u.cpu_permille), held: of((u) => u.held_mib * 2 ** 20) };
}

function allPage(sites, route, picked, only) {
  const list = sites.flatMap((site) => site.vms.map((vm) => [site, vm]));
  const top = head({ glyph: "all", title: "All servers", state: h("span", { class: "hint" }, `${many(sites.length, "server")} · ${many(list.length, "VM")}`), tabs: [["overview", "Overview"], ["vms", "Virtual machines"]], tab: route.tab, to: (tab) => `#all/${tab}` });
  if (route.tab === "vms") return [top, scroll("all vms", vmsTab(list, picked, true, false, only))];
  const on = sites.filter((site) => site.mac && !site.offline);
  const sum = (f) => on.reduce((total, site) => total + (f(site) || 0), 0);
  const cpus = sum((s) => s.mac.cpus);
  const busyCpus = sum((s) => (used(s).cpu / 1000) * s.mac.cpus);
  const states = new Map();
  for (const [site, vm] of list) {
    const [state, word] = doing(site, vm);
    states.set(word, [state, (states.get(word)?.[1] || 0) + 1]);
  }
  const wrong = list.filter(([site, vm]) => vm.problem || vm.state === "paused-disk-full" || site.failed.get(vm.id));
  const short = on.filter((site) => site.mac.free !== null && site.mac.free < 10 * 2 ** 30);
  const tile = (title, ...inside) => panel(title, h("div", { class: "p-4" }, ...inside));
  return [top, scroll("all overview",
    sites.filter((site) => site.offline).map(offlineNote),
    h("div", { class: "grid grid-cols-1 gap-4 sm:grid-cols-2 xl:grid-cols-4" },
      tile("CPU", gauge("Used by VMs", busyCpus, cpus, `${busyCpus.toFixed(1)} of ${many(cpus, "CPU")}`)),
      tile("Memory", gauge("Used by VMs", sum((s) => used(s).held), sum((s) => s.mac.memory), `${gb(sum((s) => used(s).held))} of ${gb(sum((s) => s.mac.memory))}`)),
      tile("Storage", h("p", { class: "text-title" }, gb(sum((s) => s.mac.free))), h("p", { class: "hint" }, "free for VMs")),
      tile("VMs", list.length ? h("div", { class: "grid gap-1 text-help" }, [...states].map(([word, [state, n]]) => h("p", { class: "flex justify-between gap-2" }, stateOf(state, word), h("b", { class: "font-semibold" }, String(n))))) : h("p", { class: "text-muted" }, "None yet"))),
    (wrong.length > 0 || short.length > 0) && panel("Needs attention", table(["Name", "Problem"], [
      ...wrong.map(([site, vm]) => row(`w ${named(site, vm)} ${vm.name}`, [link(pageOf(site, vm), vm.name), h("span", { class: "text-danger wrap-anywhere whitespace-normal" }, site.failed.get(vm.id) || vm.problem || "Paused: the Mac's disk is full.")])),
      ...short.map((site) => row(`f ${site.id}`, [link(serverPage(site), site.name), h("span", { class: "text-warning" }, `${gb(site.mac.free)} of disk space left. VMs pause when it runs out.`)])),
    ])),
    panel("Servers", table(["Name", "Status", "VMs", "CPU used by VMs", "Memory used by VMs", "Storage", "Address"], sites.map((site) => {
      const { cpu, held } = used(site);
      const known = site.mac && !site.offline;
      return row(site.id, [link(serverPage(site), site.name), site.offline ? stateOf("error", "Offline") : site.ready ? stateOf("running", "Connected") : stateOf("busy", "Connecting"), site.offline ? "—" : String(site.vms.length), known ? small(cpu, 1000, `${Math.round(cpu / 10)}%`) : "—", known && site.mac.memory ? small(held, site.mac.memory, `${gb(held)} of ${gb(site.mac.memory)}`) : "—", known && site.mac.free !== null ? `${gb(site.mac.free)} free` : "—", site.address || "This server"]);
    }))))];
}

// ---- What was used over time

// What each chart shows, for the line under the pointer to read: by its name.
const plots = new Map();
const clock = (secs, more) => new Date(secs * 1000).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", ...more });

// One measure over the span. `value` takes it out of a point, `words` says it, and `top` is the most
// the scale shows.
function chart({ id, title, usage, asTable, value, words, top }) {
  const { now, span, step, points } = usage;
  const from = now - span;
  const list = points.map((p) => [p[0], value(p)]);
  plots.set(id, { list, from, span, step, top, words });
  const last = list.at(-1);
  const current = last && now - last[0] < 2 * step ? words(last[1]) : "—";
  const head = h("h3", { class: "panel-title" }, title, h("span", { class: "ml-auto tabular-nums" }, current), h("button", { type: "button", class: "btn btn-plain px-2 text-help", "data-do": "as-table", "data-chart": id, "aria-pressed": String(asTable) }, asTable ? "Chart" : "Table"));
  if (!list.length) return h("section", { class: "panel" }, head, h("p", { class: "grid h-44 place-items-center p-4 text-help text-muted" }, `Nothing ran in the last ${span > 3600 ? "day" : "hour"}.`));
  if (asTable) return h("section", { class: "panel" }, head, h("div", { class: "h-44 overflow-y-auto", tabindex: "0", "aria-label": `${title}, by time` }, table(["Time", title], [...list].reverse().map(([at, v]) => row(String(at), [clock(at), words(v)])))));
  const x = (at) => (((Math.max(at, from) - from) / span) * 600).toFixed(1);
  const y = (v) => (120 - Math.min(1, v / top) * 120).toFixed(1);
  // A stretch without points is one in which nothing ran: the line stops there.
  const runs = [];
  for (const [i, p] of list.entries()) i && p[0] - list[i - 1][0] <= step ? runs.at(-1).push(p) : runs.push([p]);
  // Each point is what it was for a step, so a lone one is a short line.
  const ends = runs.map((run) => [...run, [Math.min(run.at(-1)[0] + step, now), run.at(-1)[1]]]);
  const path = (run) => run.map(([at, v], i) => `${i ? "L" : "M"}${x(at)} ${y(v)}`).join("");
  const svg = s("svg", { viewBox: "0 0 600 120", preserveAspectRatio: "none", class: "absolute inset-0 h-full w-full overflow-visible", "aria-hidden": "true" });
  for (const at of [0, 60, 120]) svg.append(s("path", { d: `M0 ${at}H600`, class: "stroke-line", "vector-effect": "non-scaling-stroke" }));
  svg.append(s("path", { d: ends.map((run) => `${path(run)}L${x(run.at(-1)[0])} 120L${x(run[0][0])} 120Z`).join(""), class: "fill-primary/10" }));
  svg.append(s("path", { d: ends.map(path).join(""), class: "fill-none stroke-2 stroke-primary", "vector-effect": "non-scaling-stroke", "stroke-linejoin": "round", "stroke-linecap": "round" }));
  const most = Math.max(...list.map((p) => p[1]));
  const plot = h("div", { class: "plot relative h-30 touch-pan-y focus-visible:outline-offset-4", "data-plot": id, tabindex: "0", role: "img", "aria-label": `${title} over the last ${span > 3600 ? "day" : "hour"}: now ${current}, at most ${words(most)}. Arrow keys read it.` },
    svg, h("span", { class: "cross pointer-events-none absolute inset-y-0 w-px bg-border", hidden: true }), h("span", { class: "tip pointer-events-none absolute -top-2 z-10 rounded-control border border-line bg-surface px-2 py-1 text-help whitespace-nowrap shadow-lg", hidden: true }));
  const times = span > 3600 ? ["24 h ago", "18", "12", "6", "Now"] : ["60 min ago", "45", "30", "15", "Now"];
  return h("section", { class: "panel" }, head, h("div", { class: "grid grid-cols-[auto_minmax(0,1fr)] gap-x-2 p-4 text-help text-muted tabular-nums" },
    h("div", { class: "flex h-30 flex-col items-end justify-between" }, [words(top), words(top / 2), "0"].map((text) => h("span", { class: "-my-2.5" }, text))), plot,
    h("span"), h("div", { class: "mt-2 flex justify-between" }, times.map((text) => h("span", null, text)))));
}

// CPU and memory side by side. `bytes` is the most memory there can be.
function performanceOf(title, usage, { span, tables, bytes }) {
  if (!usage) return null;
  // A scale on which little can be told from nothing.
  const most = Math.max(0, ...usage.points.map((p) => p[2] / 10));
  const top = [10, 20, 50].find((n) => most <= n) || 100;
  const choice = (id, name) => h("button", { type: "button", class: `btn ${span === id ? "bg-selected" : "btn-plain"}`, "data-do": "span", "data-span": id, "aria-pressed": String(span === id) }, name);
  // What is taken of the Mac can be more than the VM's own memory.
  const taken = Math.max(0, ...usage.points.map((p) => p[1] * 2 ** 20));
  const scale = taken > (bytes || 0) ? Math.ceil(taken / 2 ** 30) * 2 ** 30 : bytes;
  return h("section", { class: "grid grid-cols-1 gap-3", "data-key": "performance" }, h("div", { class: "flex items-center justify-between" }, h("h2", { class: "text-section" }, title), h("div", { class: "flex gap-1" }, choice("hour", "Hour"), choice("day", "Day"))),
    h("div", { class: "grid grid-cols-1 gap-4 md:grid-cols-2" },
      chart({ id: "cpu", title: "CPU", usage, asTable: tables.has("cpu"), value: (p) => p[2] / 10, words: (v) => `${v < 10 && v % 1 ? v.toFixed(1) : Math.round(v)}%`, top }),
      chart({ id: "memory", title: "Memory of the Mac", usage, asTable: tables.has("memory"), value: (p) => p[1] * 2 ** 20, words: gb, top: scale })));
}

// ---- What was asked

// All that was asked, and who signed in. `log` is as the server answers it.
function logPage({ entries, more, error, find }, nameOf) {
  const top = head({ glyph: "list", title: "Log", state: "", tabs: [], to: () => "" });
  const when = (ms) => new Date(ms).toLocaleString([], { day: "numeric", month: "short", year: "numeric", hour: "2-digit", minute: "2-digit", second: "2-digit" });
  const result = (t) => t.ended === null ? stateOf("busy", "In progress") : t.error !== null ? h("span", { class: "flex items-start gap-2 text-danger" }, icon("alert", "mt-0.5"), h("span", { class: "max-w-xl whitespace-normal wrap-anywhere" }, t.error)) : h("span", { class: "flex items-center gap-2" }, icon("check", "text-success"), "Done");
  return [top, scroll("log", error && h("div", { class: "banner flex gap-3", role: "alert", "data-key": "wrong" }, icon("alert", "mt-1 text-danger"), h("p", { class: "min-w-0 wrap-anywhere" }, error)),
    h("section", { class: "panel", "data-key": "log" },
      h("div", { class: "flex flex-wrap items-center gap-2 border-b border-line p-2" }, h("input", { type: "search", class: "field max-w-sm flex-1", "data-find": "log", value: find, placeholder: "Search the log", "aria-label": "Search the log", autocomplete: "off", spellcheck: "false" }), h("a", { class: "btn", href: `/api/log.csv?find=${encodeURIComponent(find)}`, download: "atrium-log.csv" }, "Export CSV")),
      !entries ? h("p", { class: "p-4 text-muted", role: "status" }, "Loading") : entries.length ? table(["Time", "Key", "From", "Action", "Object", "Server", "Detail", "Result"], entries.map((t) => { const [name, server] = nameOf(t); return row(String(t.id), [when(t.begun), t.who || h("span", { class: "text-muted" }, "Unknown"), t.sender || h("span", { class: "text-muted" }, "Atrium itself"), t.what, name || "—", server, h("span", { class: "whitespace-normal" }, t.detail || "—"), result(t)]); })) : h("p", { class: "p-4 text-muted" }, find ? "Nothing in the log has that." : "Nothing was asked yet."),
      more && h("div", { class: "border-t border-line p-2" }, button("Show Older", "", "", { "data-do": "older" }))),
    h("p", { class: "hint", "data-key": "about" }, "What was changed or refused, sign-ins, and what Atrium did by itself: the last 20,000. It is of what was asked through this Atrium. What was done in Limina's own app is not in it, nor is what was typed in a console."))];
}

function tasksPanel(tasks, open, nameOf, log) {
  const going = tasks.filter((t) => t.ended === null).length;
  const today = new Date().toDateString();
  const when = (ms) => (new Date(ms).toDateString() === today ? "" : `${new Date(ms).toLocaleDateString([], { day: "numeric", month: "short" })} `) + clock(ms / 1000, { second: "2-digit" });
  const took = (ms) => (ms < 1000 ? "" : ms < 60000 ? `in ${Math.round(ms / 1000)} s` : `in ${Math.floor(ms / 60000)} min ${Math.round((ms % 60000) / 1000)} s`);
  const stop = (t) => log && / to server$/.test(t.what) && button("Cancel", "", "h-6 px-2", { "data-do": "stop-copying", "data-task": t.id, "aria-label": `Cancel: ${t.what}, ${t.name}` });
  const result = (t) => t.ended === null ? h("span", { class: "flex items-center gap-3" }, stateOf("busy", t.doing || "In progress"), stop(t)) : t.error !== null ? h("span", { class: "flex items-start gap-2 text-danger" }, icon("alert", "mt-0.5"), h("span", { class: "max-w-xl whitespace-normal wrap-anywhere" }, t.who === "Atrium" ? t.error : `Failed: ${t.error}`)) : h("span", { class: "flex items-center gap-2" }, icon("check", "text-success"), "Done", h("span", { class: "text-muted" }, took(t.ended - t.begun)));
  return h("section", null,
    h("h2", { class: "flex h-10 items-center border-t border-line px-2 text-help" }, h("button", { type: "button", class: "flex h-8 cursor-pointer items-center gap-2 rounded-control px-2 font-semibold hover:bg-hover", "data-do": "tasks", "aria-expanded": String(open) }, icon(open ? "down" : "right"), "Recent tasks"), h("span", { class: "text-muted", role: "status" }, going ? `${going} in progress` : ""), log && h("span", { class: "ml-auto px-2" }, link("#log", "Full Log"))),
    open && h("div", { class: "h-40 overflow-auto border-t border-line", "data-key": "list", tabindex: "0", "aria-label": "Recent tasks" }, tasks.length ? table(["Time", "Task", "Object", "Server", "Key", "Result"], tasks.map((t) => { const [name, server] = nameOf(t); return row(String(t.id), [when(t.begun), t.what, name, server, t.who, result(t)]); })) : h("p", { class: "p-4 text-help text-muted" }, "What is asked here, such as to start a VM, is listed here with what came of it.")));
}

// What takes the space of the volume a server's VMs are on, the largest first.
function storageOf(site, { space, error }) {
  const wrong = error && h("div", { class: "banner flex gap-3", role: "alert", "data-key": "no space" }, icon("alert", "mt-1 text-danger"), h("p", { class: "min-w-0 wrap-anywhere" }, error));
  if (!space) return wrong || loading("space");
  const { total, free, vms, images } = space;
  const all = (vm) => vm.files + vm.snapshots.bytes + vm.backups.bytes;
  const kept = ({ count, bytes }, tab, vm) => (count ? link(pageOf(site, vm, tab), `${count}, ${gb(bytes)}`) : "—");
  return [
    wrong,
    total && h("section", { class: "panel grid gap-1 p-4", "data-key": "volume" }, gauge("Disk of the VMs", total - free, total, `${gb(free)} free of ${gb(total)}. Other files of the Mac are on it too.`)),
    h("section", { class: "panel", "data-key": "vms" }, h("h2", { class: "panel-title" }, "Virtual machines"),
      vms.length ? table(["Name", "VM", "Snapshots", "Backups", "Backups are in"], [...vms].sort((a, b) => all(b) - all(a)).map((vm) => row(vm.id || vm.name, [link(pageOf(site, vm), vm.name), gb(vm.files), kept(vm.snapshots, "snapshots", vm), vm.away ? "Not there now" : kept(vm.backups, "backups", vm), vm.folder || "—"])))
        : h("p", { class: "p-4 text-muted" }, "There are no VMs."),
      h("p", { class: "hint px-4 py-3" }, "Of snapshots and backups, this is what deleting them frees at least. A snapshot shares with its VM what has not changed since, so it grows as the VM changes. VMs moved to the Trash take their space until it is emptied.")),
    h("section", { class: "panel", "data-key": "images" }, h("h2", { class: "panel-title" }, "Downloaded images"),
      h("div", { class: "flex flex-wrap items-center gap-4 p-4" }, h("p", { class: "min-w-0 flex-1" }, images.count ? `${many(images.count, "file")}, ${gb(images.bytes)}` : "There are none."), images.count > 0 && may(site.role, "administrator") && button("Delete…", "", "btn-danger", { "data-do": "forget-images", "data-site": site.id, "aria-label": "Delete the downloaded images" })),
      h("p", { class: "hint px-4 pb-4" }, "What new VMs with a system on them start from. The VMs there are do not need them."))];
}

const ALERTS = [["backups", "Backups", "One failed or was left out, or the VM did not start again after it."], ["runs", "VMs", "One stopped by itself, or was not started or shut down at the time set for it."], ["space", "Disk space", "Less than 10 GB is free for VMs, or a disk in a guest is 90% full. What is in a guest is known from Limina's agent."]];
// What a server's Mac notifies of. `choice` is null until it is known.
function alertsOf(site, { choice, error, said }) {
  const wrong = error && h("div", { class: "banner flex gap-3", role: "alert", "data-key": "alerts wrong" }, icon("alert", "mt-1 text-danger"), h("p", { class: "min-w-0 wrap-anywhere" }, error));
  if (!choice) return wrong || loading("alerts");
  return [wrong, h("section", { class: "panel", "data-key": "alerts" }, h("h2", { class: "panel-title" }, `Notifications on ${site.name}`),
    h("div", { class: "grid gap-4 p-4" }, ALERTS.map(([id, name, about]) => h("div", { class: "grid grid-cols-[auto_1fr] items-center gap-x-2" }, h("input", { id: `alert-${id}`, type: "checkbox", class: "check", checked: choice[id], "data-alert": id, disabled: Boolean(site.offline), "aria-describedby": `alert-${id}-about` }), h("label", { class: "label", for: `alert-${id}` }, name), h("p", { id: `alert-${id}-about`, class: "hint col-start-2" }, about)))),
    h("div", { class: "flex flex-wrap items-center gap-3 border-t border-line p-4" }, button("Send a Test", "", "", { "data-do": "test-alert", "data-site": site.id, disabled: Boolean(site.offline) }), h("p", { class: "hint", role: "status" }, said))),
  h("p", { class: "hint", "data-key": "about" }, "They are shown on that Mac, and come from Script Editor, as Atrium is not an app. If none arrives, allow them in System Settings, Notifications, Script Editor. What is not shown is still in the log.")];
}

function serverPageOf(site, route, picked, over) {
  const actions = [site.server && site.ours && button("Remove…", "", "", { "data-do": "remove", "data-site": site.id })];
  const top = head({ glyph: "server", title: site.name, state: site.offline ? stateOf("error", "Offline") : site.ready ? stateOf("running", "Connected") : stateOf("busy", "Connecting"), actions, tabs: [["summary", "Summary"], ["vms", "Virtual machines"], ["images", "Installer images"], ["storage", "Storage"], ...(may(site.role, "administrator") ? [["alerts", "Alerts"]] : [])], tab: route.tab, to: (tab) => serverPage(site, tab) });
  const key = `server ${site.id} ${route.tab}`;
  if (!site.ready && !site.offline) return [top, loading(key)];
  const note = site.offline && offlineNote(site);
  const list = site.vms.map((vm) => [site, vm]);
  if (route.tab === "vms") return [top, scroll(key, note, vmsTab(list, picked, false, !site.offline && may(site.role, "administrator") && site.id, over.only))];
  if (route.tab === "images") return [top, scroll(key, note, imagesOf(site, over.uploads))];
  if (route.tab === "storage") return [top, scroll(key, note, storageOf(site, over.room))];
  if (route.tab === "alerts" && may(site.role, "administrator")) return [top, scroll(key, note, alertsOf(site, over.alerts))];
  const { cpu, held } = used(site);
  const mac = site.mac;
  return [top, scroll(key, note, h("div", { class: "grid grid-cols-1 items-start gap-4 xl:grid-cols-[minmax(0,1fr)_22rem]" },
    h("div", { class: "grid min-w-0 grid-cols-1 gap-4" },
      mac && h("section", { class: "panel grid grid-cols-1 gap-6 p-4 sm:grid-cols-3" }, gauge("CPU used by VMs", cpu, 1000, `of ${many(mac.cpus, "CPU")}`), gauge("Memory used by VMs", held, mac.memory, mac.memory ? `${gb(held)} of ${gb(mac.memory)}` : ""), h("div", { class: "grid content-start gap-1" }, h("p", { class: "text-muted" }, "Storage"), h("p", { class: "text-heading" }, mac.free === null ? "—" : gb(mac.free)), h("p", { class: "hint" }, "free for VMs. ", link(serverPage(site, "storage"), "What takes space")))),
      performanceOf("The VMs' use of this Mac", over.usage, { ...over, bytes: mac?.memory }),
      panel("Virtual machines", list.length ? vmTable(list) : h("div", { class: "grid justify-items-center gap-2 p-8 text-center" }, h("h3", { class: "text-section" }, "There are no VMs on this server yet"), h("p", { class: "text-muted" }, may(site.role, "administrator") ? "Make one here with an installer ISO, or make it in Limina on the Mac: it shows up in this list." : "One that an administrator makes shows up in this list.")))),
    panel("Server", facts([["Name", site.name], ["Address", site.address || "This server"], ["CPUs", mac && String(mac.cpus)], ["Memory", mac?.memory && gb(mac.memory)], ["Interfaces", mac?.uplinks.map((u) => u.label).join(", ")]]))))];
}

const ABOUT_ROLES = [["Viewer", "Sees every VM, its settings, its console and its screen. Changes nothing."], ["Operator", "Also starts, stops and suspends VMs, takes snapshots of them, and uses their consoles and screens."], ["Administrator", "Also makes, changes and deletes VMs, agrees to what one reaches on its Mac, and manages servers and keys."]];
const roleName = (role) => ABOUT_ROLES[ROLES.indexOf(role)][0];

// Who can sign in here. `keys` is null until they are known.
function keysPage(keys, error) {
  const top = head({ glyph: "key", title: "Keys", state: "", actions: [button("New Key…", "plus", "", { "data-do": "new-key" })], tabs: [], to: () => "" });
  const made = (text) => new Date(text).toLocaleDateString([], { day: "numeric", month: "short", year: "numeric" });
  return [top, scroll("keys", error && h("div", { class: "banner flex gap-3", role: "alert", "data-key": "wrong" }, icon("alert", "mt-1 text-danger"), h("p", { class: "min-w-0 wrap-anywhere" }, error)),
    panel("Who can sign in to this Atrium", keys ? table(["Name", "Role", "Made", h("span", { class: "sr-only" }, "Actions")], keys.map((key) => row(key.name, [
      [key.name, key.yours && h("span", { class: "ml-2 text-muted" }, "yours")], roleName(key.role), made(key.created),
      h("div", { class: "flex justify-end gap-2" }, button("Change Role…", "", "", { "data-do": "change-key", "data-name": key.name, "aria-label": `Change the role of ${key.name}` }), button("Revoke…", "", "btn-danger", { "data-do": "revoke-key", "data-name": key.name, "aria-label": `Revoke ${key.name}` })),
    ]))) : h("p", { class: "p-4 text-muted", role: "status" }, "Loading")),
    panel("Roles", facts(ABOUT_ROLES), h("p", { class: "hint px-4 pb-4" }, "A server added to this one is used with the key it was added with. A role here holds there too, and can be less there if that key's is."))) ];
}

const fileOf = (path) => path.split("/").pop();
function drivesOf(settings) {
  return table(["Drive", "File", "Size"], settings.order.map((place, i) => {
    const disk = place.kind === "disk" ? settings.disks[place.index] : null;
    const cd = disk ? null : settings.cdroms[place.index];
    const { path } = disk || cd;
    return row(`${place.kind} ${place.index}`, [h("span", { class: "flex items-center gap-2" }, icon(disk ? "disk" : "cd", "text-muted"), disk ? "Disk" : "CD-ROM", i === 0 && h("span", { class: "text-success" }, "Starts first")), h("span", { title: path }, fileOf(path)), disk ? (disk.size ? small(disk.allocated || 0, disk.size, `${gb(disk.allocated || 0)} of ${gb(disk.size)}`) : "—") : cd.problem ? h("span", { class: "text-danger" }, "Not there") : ""]);
  }));
}

// What the agent in a VM says of its guest. A server whose limina does not say has no such part.
function guestOf(site, vm) {
  const { agent, hostname, kernel, disks, nics } = vm.guest;
  const about = { "data-vm": named(site, vm), disabled: site.busy.has(vm.id) || Boolean(site.offline) };
  const version = agent?.name.split("/")[1];
  const says = { current: "up to date", other: "Limina has another version", old: "too old to update from here" };
  const told = agent ? [version, says[agent.standing]].filter(Boolean).join(", ") : "Not connected";
  const act = canMake(vm) && (agent?.standing === "other" ? button("Update Agent", "", "", { "data-do": "update-agent", ...about }) : (!agent || agent.standing === "old") && button("Install Agent…", "", "", { "data-do": "install-agent", ...about }));
  const mib = (n) => gb(n * 2 ** 20);
  // Space its disk has that it does not, as after the disk was made larger.
  const more = (d) => d.room_mib > 0 && h("p", { class: "hint mt-1 whitespace-normal" }, `${mib(d.room_mib)} more on its disk. ${d.stuck || ""}`);
  const grow = (d) => d.room_mib > 0 && !d.stuck && canMake(vm) && h("div", { class: "flex justify-end" }, button("Grow…", "", "", { "data-do": "grow-in-guest", "data-mount": d.mount, "aria-label": `Grow ${d.mount}`, ...about }));
  const full = disks.map((d) => row(d.mount, [d.mount, h("div", null, small(d.used_mib, d.total_mib, `${mib(d.used_mib)} of ${mib(d.total_mib)}`), more(d)), grow(d)]));
  return h("section", { class: "panel", "data-key": "guest" },
    h("div", { class: "flex flex-wrap items-center justify-between gap-2 border-b border-line pr-2" }, h("h2", { class: "panel-title border-0" }, "Guest"), act),
    facts([["Agent", told], ["Host name", hostname], ["Kernel", kernel], ...nics.map((n) => [n.name, n.addresses.join(", ")])]),
    !agent && h("p", { class: "hint px-4 pb-4" }, "With Limina's agent, a guest says here how full its disks are and what its addresses are, and can be shut down more reliably."),
    full.length > 0 && table(["Disk in the guest", "Used", h("span", { class: "sr-only" }, "Actions")], full));
}

// The ISOs a server offers for new VMs. `uploads` are those on their way there from this page.
function imagesOf(site, uploads) {
  // An older Atrium there tells only their names, and takes none.
  const { images, isos } = site;
  const makes = Boolean(isos) && !site.offline && may(site.role, "administrator");
  const list = isos || (images || []).map((name) => ({ name }));
  const coming = uploads.filter((one) => one.site === site);
  const named = (name) => h("span", { class: "flex items-center gap-2" }, icon("cd", "text-muted"), h("span", { class: "wrap-anywhere whitespace-normal" }, name));
  const rows = [
    ...coming.map((one) => row(`coming ${one.name}`, [named(one.name), one.error ? h("span", { class: "text-danger wrap-anywhere whitespace-normal", role: "alert" }, one.error) : `${gb(one.sent)} of ${gb(one.size)}`, h("div", { class: "flex justify-end" }, button(one.error ? "Dismiss" : "Cancel", "", "", { "data-do": "stop-upload", "data-upload": one.id, "aria-label": `${one.error ? "Dismiss" : "Cancel"} ${one.name}` }))])),
    ...list.map((iso) => row(iso.name, [named(iso.name), iso.bytes === undefined ? "" : gb(iso.bytes), makes && iso.uploaded && h("div", { class: "flex justify-end" }, button("Delete…", "", "btn-danger", { "data-do": "drop-image", "data-site": site.id, "data-image": iso.name, "aria-label": `Delete ${iso.name}` }))])),
  ];
  return [h("section", { class: "panel", "data-key": "installers" }, h("h2", { class: "panel-title" }, "Installer images"),
    makes && h("div", { class: "border-b border-line p-2" }, button("Upload ISO…", "plus", "", { "data-do": "upload-image", "data-site": site.id })),
    rows.length ? table(["Name", "Size", h("span", { class: "sr-only" }, "Actions")], rows) : h("p", { class: "p-4 text-muted" }, "There are none yet.")),
  h("p", { class: "hint", "data-key": "about" }, `They are offered for a new VM on ${site.name}.`, makes && " An upload goes on while this page is open. ISOs of a folder on that Mac are here too if Atrium is started with it, as in ", makes && h("code", null, "atrium serve --images ~/Downloads"), makes && ".")];
}

// What a VM was, to go back to. `shots` is { list, error }, with no list until it is known.
function snapshotsOf(site, vm, { list, error }) {
  const key = named(site, vm);
  const off = vm.state === "stopped" && !site.busy.has(vm.id) && !site.offline;
  const taken = (text) => new Date(text).toLocaleString([], { day: "numeric", month: "short", year: "numeric", hour: "2-digit", minute: "2-digit" });
  const why = vm.state === "stopped" ? "" : vm.state === "suspended" || vm.state === "parked" ? "Resume the VM and shut it down to take a snapshot or go back to one." : "Shut the VM down to take a snapshot or go back to one.";
  return [error && h("div", { class: "banner flex gap-3", role: "alert", "data-key": "shots wrong" }, icon("alert", "mt-1 text-danger"), h("p", { class: "min-w-0 wrap-anywhere whitespace-pre-wrap" }, error)),
    h("section", { class: "panel", "data-key": "shots" },
      canUse(vm) && h("div", { class: "flex flex-wrap items-center gap-3 border-b border-line p-2" }, button("Take Snapshot…", "plus", "", { "data-do": "take", "data-vm": key, disabled: !off || !list }), why && h("span", { class: "hint" }, why)),
      !list ? !error && h("p", { class: "p-4 text-muted", role: "status" }, "Loading") : list.length ? table(["Name", "Taken", h("span", { class: "sr-only" }, "Actions")], list.map((shot) => row(shot.id, [shot.name, taken(shot.taken),
        canMake(vm) && h("div", { class: "flex justify-end gap-2" }, button("Go Back…", "", "", { "data-do": "go-back", "data-vm": key, "data-shot": shot.id, disabled: !off, "aria-label": `Go back to ${shot.name}` }), button("Delete…", "", "btn-danger", { "data-do": "drop-shot", "data-vm": key, "data-shot": shot.id, disabled: site.busy.has(vm.id) || Boolean(site.offline), "aria-label": `Delete ${shot.name}` }))]))) : h("p", { class: "p-4 text-muted" }, "There are none. Take one before an upgrade or an experiment, to go back to if it goes wrong.")),
    h("p", { class: "hint", "data-key": "about" }, "A snapshot has the disks in the VM's folder, its settings, TPM and firmware variables. It takes little room at first, and more as the VM changes. It is on the same Mac as the VM and goes to the Trash with it, so it is no backup.")];
}

const clockOf = ({ hour, minute }) => `${String(hour).padStart(2, "0")}:${String(minute).padStart(2, "0")}`;
const everyOf = (plan) => `every ${plan.weekday === undefined || plan.weekday === null ? "day" : DAYS[plan.weekday]} at ${clockOf(plan)}`;
const dateOf = (when) => new Date(when).toLocaleString([], { day: "numeric", month: "short", year: "numeric", hour: "2-digit", minute: "2-digit" });

// A VM's backups. `list` is what its server answers: the schedule, those there are, and what one
// being made is at.
function backupsOf(site, vm, { list, error }) {
  const about = { "data-vm": named(site, vm) };
  const busy = site.busy.has(vm.id) || Boolean(site.offline) || Boolean(list?.doing !== null && list);
  const wrong = error && h("div", { class: "banner flex gap-3", role: "alert", "data-key": "backups wrong" }, icon("alert", "mt-1 text-danger"), h("p", { class: "min-w-0 wrap-anywhere whitespace-pre-wrap" }, error));
  if (!list) return [wrong || loading("backups")];
  const { schedule: plan, backups, away, doing } = list;
  const off = vm.state === "stopped" && !busy;
  const failed = plan?.error && h("div", { class: "banner flex gap-3", role: "alert", "data-key": "last failed" }, icon("alert", "mt-1 text-danger"), h("p", { class: "min-w-0 wrap-anywhere" }, `The last backup failed: ${plan.error}`));
  const gone = away && h("div", { class: "banner flex gap-3", role: "alert", "data-key": "away" }, icon("alert", "mt-1 text-danger"), h("p", { class: "min-w-0 wrap-anywhere" }, `${plan.folder} is not there now. Connect the disk it is on.`));
  return [wrong, failed, gone,
    h("section", { class: "panel", "data-key": "plan" },
      h("div", { class: "flex flex-wrap items-center gap-2 border-b border-line p-2" },
        canMake(vm) && button(plan ? "Change Schedule…" : "Schedule Backups…", plan ? "" : "plus", "", { "data-do": "plan", ...about, disabled: busy }),
        plan && canUse(vm) && button(isUp(vm) ? "Back Up Now…" : "Back Up Now", "", "", { "data-do": "back-up", ...about, disabled: busy || away }),
        plan && canMake(vm) && button("Turn Off…", "", "btn-danger", { "data-do": "end-backups", ...about, disabled: busy }),
        doing !== null && stateOf("busy", doing || "Backing up")),
      plan ? facts([["When", everyOf(plan).replace("e", "E")], ["Next", dateOf(plan.next * 1000)], ["If running", "Shut down, copied and started again"], ["Keeps", plan.keep === 1 ? "The newest" : `The newest ${plan.keep}`], ["Folder", plan.into]]) : h("p", { class: "p-4 text-muted" }, `${vm.name} is not backed up.`)),
    plan && h("section", { class: "panel", "data-key": "backups" }, backups.length ? table(["Backup of", h("span", { class: "sr-only" }, "Actions")], backups.map((one) => row(one.id, [dateOf(one.taken),
      canMake(vm) && h("div", { class: "flex justify-end gap-2" }, button("Go Back…", "", "", { "data-do": "go-to-backup", ...about, "data-shot": one.id, disabled: !off, "aria-label": `Go back to ${dateOf(one.taken)}` }), button("New VM…", "", "", { "data-do": "from-backup", ...about, "data-shot": one.id, disabled: busy, "aria-label": `New VM from the backup of ${dateOf(one.taken)}` }), button("Delete…", "", "btn-danger", { "data-do": "drop-backup", ...about, "data-shot": one.id, disabled: busy, "aria-label": `Delete the backup of ${dateOf(one.taken)}` }))])))
      : h("p", { class: "p-4 text-muted" }, away ? "The backups cannot be listed now." : "There are none yet.")),
    h("p", { class: "hint", "data-key": "about" }, `A backup has the disks in the VM's folder, its settings, TPM and firmware variables. Atrium has to be running on ${site.name} at the time, and the Mac awake. A VM in use more than half an hour after the time is not shut down late: that backup is left out.${vm.state === "stopped" ? "" : " Shut the VM down to go back to a backup."}`)];
}

function vmPage(site, vm, route, settings, over) {
  const key = named(site, vm);
  const [state, word, more] = doing(site, vm);
  const busy = site.busy.has(vm.id) || Boolean(site.offline);
  const about = { "data-vm": key, disabled: busy };
  const actions = vm.id && [
    vm.template && canClone(vm) && button("New VM from This…", "plus", "btn-primary", { "data-do": "make-from", ...about }),
    canStart(vm) && button(vm.state === "suspended" ? "Resume" : "Start", "play", "btn-primary", { "data-do": "start", ...about }),
    canStop(vm) && button("Stop", "stop", "", { "data-do": "stop", ...about }),
    !vm.problem && h("a", { class: "btn", href: pageOf(site, vm, "console") }, icon("term"), "Console"),
    button("Actions", "down", "", { "data-do": "menu", "data-vm": key, "aria-haspopup": "true" }),
  ];
  const tabs = [["summary", "Summary"], ...(vm.id && !vm.problem ? [["console", "Console"], ["screen", "Screen"], ["hardware", "Hardware"], ["options", "Options"], ["snapshots", "Snapshots"], ["backups", "Backups"]] : [])];
  const tab = tabs.some(([id]) => id === route.tab) ? route.tab : "summary";
  const top = head({ glyph: logo(vm.system, "size-5"), title: vm.name, state: stateOf(state, word), actions, tabs, tab, to: (t) => pageOf(site, vm, t) });
  const wrong = site.failed.get(vm.id) || vm.problem;
  const notes = [site.offline && offlineNote(site), wrong && h("div", { class: "banner flex gap-3", role: "alert", "data-key": "wrong" }, icon("alert", "mt-1 text-danger"), h("p", { class: "min-w-0 wrap-anywhere whitespace-pre-wrap" }, wrong)), more && h("div", { class: "banner", "data-key": "more" }, `${more}.`)];
  const query = new URLSearchParams({ vm: vm.id, ...(site.server && { server: site.id }) });
  if (tab === "snapshots") return [top, scroll(`snapshots ${key}`, notes, snapshotsOf(site, vm, over.shots))];
  if (tab === "backups") return [top, scroll(`backups ${key}`, notes, backupsOf(site, vm, over.shots))];
  if (tab !== "summary") {
    const page = tab === "hardware" || tab === "options" ? "settings" : tab;
    const src = `/${page}?${query}${page === "settings" ? `#${tab}${route.section ? `/${route.section}` : ""}` : ""}`;
    return [top, wrong && h("div", { class: "p-4", "data-key": "notes" }, notes), h("iframe", { class: "min-h-0 w-full flex-1 bg-canvas", "data-key": `${page} ${key}`, title: vm.name, src, allow: "clipboard-read; clipboard-write" })];
  }
  const bytes = bytesOf(vm.memory);
  const memory = memoryOf(vm);
  const disks = settings?.disks || [];
  const room = disks.reduce((sum, d) => sum + (d.size || 0), 0);
  const taken = disks.reduce((sum, d) => sum + (d.allocated || 0), 0);
  const netName = ({ mode, uplink }) => ({ none: "None", nat: "NAT" })[mode] || `Bridged${uplink ? ` to ${uplink}` : ""}`;
  const nets = settings && (settings.network.mode === "none" ? [settings.network] : [settings.network, ...(settings.more_networks || [])]).map(netName).join(", ");
  const open = (to, label, glyph) => h("a", { class: "btn flex-1", href: pageOf(site, vm, to) }, icon(glyph), label);
  return [top, scroll(`vm ${key}`, notes, !vm.problem && h("div", { class: "grid grid-cols-1 items-start gap-4 xl:grid-cols-[minmax(0,1fr)_22rem]", "data-key": "summary" },
    h("div", { class: "grid min-w-0 grid-cols-1 gap-4" },
      h("section", { class: "panel grid grid-cols-1 gap-6 p-4 sm:grid-cols-3" }, gauge("CPU", vm.usage?.cpu_permille || 0, 1000, vm.usage ? "of the Mac" : "Not running"), h("div", { class: "grid content-start gap-1" }, gauge("Memory", memory.used, memory.known ? memory.whole : 0, vm.usage ? memory.words || "The guest does not say what it uses" : "Not running"), vm.usage && h("p", { class: "hint" }, `Takes ${memory.mac} of the Mac`)), gauge("Disks", taken, room, settings ? `${gb(taken)} of ${gb(room)}` : "")),
      performanceOf("Performance", over.usage, { ...over, bytes }),
      vm.guest && vm.state === "running" && guestOf(site, vm),
      settings && panel("Drives", drivesOf(settings))),
    h("div", { class: "grid min-w-0 grid-cols-1 gap-4" },
      h("section", { class: "panel overflow-hidden" },
        h("a", { class: "relative block h-52 bg-glass", href: pageOf(site, vm, "console"), "aria-label": `Open the console of ${vm.name}` }, isUp(vm) && !site.offline ? h("iframe", { class: "pointer-events-none h-full w-full", tabindex: "-1", "aria-hidden": "true", title: "", src: `/console?${query}&preview`, "data-key": "preview" }) : h("span", { class: "grid h-full place-items-center text-help text-chrome-muted", "data-key": "off" }, "Not running")),
        h("div", { class: "flex gap-2 border-t border-line p-2" }, open("console", "Console", "term"), open("screen", "Screen", "display"))),
      panel("General", facts([["Server", link(serverPage(site), site.name)], ["Folder", vm.folder], ["Tags", vm.tags?.length > 0 && chips(vm.tags)], ["System", vm.system], ["CPUs", vm.cpus && String(vm.cpus)], ["Memory", vm.memory && `Up to ${sizeOf(vm.memory)}`], ["Network", nets], ["Address", [vm.address, ...others(vm)].filter(Boolean).join(", ")], ["SSH", vm.ssh_port && `Port ${vm.ssh_port} on ${site.name}`], ["Window", settings && (settings.window ? "On the Mac" : "None")], ["TPM", settings && (settings.tpm ? "On" : "Off")], ["Location", settings?.location]]))))) ];
}
