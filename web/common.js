// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// What the pages share.
"use strict";

const $ = (id) => document.getElementById(id);

// Light or dark, where that was chosen and not left to the system. The tabs are told by `storage`.
const theme = () => (document.documentElement.dataset.theme = localStorage.getItem("theme") || "");
theme();
addEventListener("storage", theme);

// A tab of the main page, and not a page of its own.
const framed = window !== top;
if (framed) document.body.classList.add("framed");

class SignedOut extends Error {}

async function call(method, path, body) {
  const response = await fetch(path, {
    method,
    headers: body ? { "content-type": "application/json" } : {},
    body: body && JSON.stringify(body),
  });
  if (response.status === 204) return null;
  const answer = await response.json().catch(() => ({}));
  if (response.ok) return answer;
  const message = answer.error || `The server answered ${response.status}.`;
  throw response.status === 401 ? new SignedOut(message) : Object.assign(new Error(message), { asks: answer.asks, agree: answer.agree });
}

// What a key may do. The server decides; the page leaves out what would be refused.
const ROLES = ["viewer", "operator", "administrator"];
const may = (role, least) => ROLES.indexOf(role) >= ROLES.indexOf(least);
// What it may do on the server that answered with this list. One from before roles does not say.
const roleIn = async (list) => list.role || (await call("GET", "/api/me")).role;

// Start a VM, whose requests are at `path`. One that needs agreement is asked about here, if the
// key is an administrator's. What was agreed to is only what was shown.
let asking = Promise.resolve();
async function startVm(path, role) {
  let refused;
  try {
    return await call("POST", path("start"));
  } catch (e) {
    if (!e.agree || !may(role, "administrator")) throw e;
    refused = e;
  }
  for (;;) {
    const [first, ...list] = refused.asks.split("\n");
    const [name, about] = first.split(" needs your agreement to start. ");
    const text = `${about}${list.map((line) => `\n${line.trim().replace(/\s{2,}/g, ": ")}`).join("")}\n\n“This Mac” is the one the VM is on. Agree only if you expected this: whoever uses the VM can then use it too. It is remembered for its next starts.`;
    // One question at a time, when several VMs are started.
    asking = asking.then(() => ask(`Start ${name}?`, text, "Agree and Start"));
    if ((await asking) !== "yes") throw new Error("Not started: what it asks for was not agreed to.");
    try {
      return await call("POST", path("agree"), { agree: refused.agree });
    } catch (e) {
      // It asks for something else by now.
      if (!e.agree) throw e;
      refused = e;
    }
  }
}

// What failed, in words: the browser's own are about JavaScript.
const why = (e) => (e instanceof TypeError ? "The server does not answer." : e.message);

const gb = (bytes) => (bytes < 2 ** 30 ? `${Math.round(bytes / 2 ** 20)} MB` : `${+(bytes / 2 ** 30).toFixed(1)} GB`);

// Where the VMs of a server are asked for: this one's own, or those of another it passes requests on to.
const vmsOf = (server) => (server ? `/api/servers/${encodeURIComponent(server)}/vms` : "/api/vms");

// The address of a VM's tab in the main page, and there of a section of its settings.
const tabOf = (server, id, tab, section) => `/#vm/${[server || "here", id, tab, ...(section ? [section] : [])].map(encodeURIComponent).join("/")}`;

// The VM a page of its own is for, as its address says.
function here() {
  const query = new URLSearchParams(location.search);
  const id = query.get("vm") || "";
  const list = vmsOf(query.get("server"));
  return { id, list, path: (verb) => `${list}/${encodeURIComponent(id)}/${verb}`, page: (tab, section) => tabOf(query.get("server"), id, tab, section) };
}

const ICONS = {
  all: "M2 13.5V6l6-3.5L14 6v7.5z M6 13.5V9h4v4.5",
  alert: "M8 2.5 14.5 13.5h-13z M8 6.5v3.2 M8 11.6v.1",
  back: "M9.5 3.5 5 8l4.5 4.5",
  check: "M3.5 8.5l3 3 6-7",
  close: "M4 4l8 8 M12 4l-8 8",
  copy: "M5.5 5.5h7v7h-7z M3.5 10.5v-7h7",
  cd: "M8 2a6 6 0 1 0 0 12A6 6 0 0 0 8 2z M8 6.5a1.5 1.5 0 1 0 0 3 1.5 1.5 0 0 0 0-3z",
  cpu: "M4.5 4.5h7v7h-7z M6.5 2v2.5 M9.5 2v2.5 M6.5 11.5V14 M9.5 11.5V14 M2 6.5h2.5 M2 9.5h2.5 M11.5 6.5H14 M11.5 9.5H14",
  disk: "M2.5 9.5h11v4h-11z M2.5 9.5l2-6h7l2 6 M11 11.5v.1",
  display: "M2 3h12v8H2z M6 13.5h4 M8 11v2.5",
  list: "M5.5 4h8 M5.5 8h8 M5.5 12h8 M2.5 4v.1 M2.5 8v.1 M2.5 12v.1",
  key: "M5.5 7.5a3 3 0 1 0 0 6 3 3 0 0 0 0-6z M7.7 8.3 13.5 2.5 M11 5l2 2",
  down: "M4 6.5 8 10.5l4-4",
  folder: "M2 4h4l1.5 1.5H14v7H2z",
  general: "M2.5 3.5h11v9h-11z M5 6.5h6 M5 9.5h4",
  leave: "M9 3H3v10h6 M6.5 8h7 M11 5.5 13.5 8 11 10.5",
  mem: "M1.5 5h13v6h-13z M4.5 7v2 M7 7v2 M9.5 7v2 M12 7v2",
  menu: "M2.5 4.5h11 M2.5 8h11 M2.5 11.5h11",
  more: "M3.5 8v.1 M8 8v.1 M12.5 8v.1",
  network: "M8 2a6 6 0 1 0 0 12A6 6 0 0 0 8 2z M2 8h12 M8 2c-4 4-4 8 0 12 M8 2c4 4 4 8 0 12",
  pause: "M5.5 3.5v9 M10.5 3.5v9",
  person: "M8 2.5a2.75 2.75 0 1 0 0 5.5 2.75 2.75 0 0 0 0-5.5z M2.5 13.5c.5-2.5 2.5-3.5 5.5-3.5s5 1 5.5 3.5",
  play: "M5 3l8 5-8 5z",
  plus: "M8 3v10 M3 8h10",
  right: "M6.5 4l4 4-4 4",
  search: "M7 2.5a4.5 4.5 0 1 0 0 9 4.5 4.5 0 0 0 0-9z M10.5 10.5 14 14",
  server: "M2.5 3h11v4h-11z M2.5 9h11v4h-11z M5 5v.1 M5 11v.1",
  shield: "M8 2l5 2v4c0 3-2 5-5 6-3-1-5-3-5-6V4z",
  sliders: "M2.5 5h6 M11.5 5h2 M10 3.5v3 M2.5 11h2 M7.5 11h6 M6 9.5v3",
  stop: "M4 4h8v8H4z",
  term: "M2 3h12v10H2z M4.5 6l2 2-2 2 M8 10h3",
  theme: "M8 2a6 6 0 1 0 0 12z M8 2a6 6 0 0 1 0 12",
  up: "M4 9.5 8 5.5l4 4",
};

function icon(name, classes = "") {
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  for (const [key, value] of Object.entries({ viewBox: "0 0 16 16", fill: "none", stroke: "currentColor", "stroke-width": name === "more" ? 2.2 : 1.4, "stroke-linecap": "round", "stroke-linejoin": "round", "aria-hidden": "true", class: `icon ${classes}` })) svg.setAttribute(key, value);
  const path = document.createElementNS(svg.namespaceURI, "path");
  path.setAttribute("d", ICONS[name]);
  svg.append(path);
  return svg;
}

// Put the pictures a page names with `data-icon` in place.
function pictures(root) {
  for (const at of root.querySelectorAll("[data-icon]")) at.prepend(icon(at.dataset.icon));
  for (const template of root.querySelectorAll("template")) pictures(template.content);
}
pictures(document);

function element(tag, classes, text) {
  const at = document.createElement(tag);
  at.className = classes || "";
  if (text !== undefined) at.textContent = text;
  return at;
}

const STATES = {
  stopped: ["Stopped"],
  suspended: ["Suspended"],
  running: ["Running"],
  "paused-disk-full": ["Paused", "The Mac's disk is full"],
  parked: ["Suspended", "Its window is open on the Mac"],
  stopping: ["Shutting down"],
  suspending: ["Suspending"],
  error: ["Error"],
};

// Ask something that has to be answered first. Answers "yes", "other", or "" for cancel.
function ask(title, text, yes, { danger = false, other = "", only = false } = {}) {
  const dialog = element("dialog", "dialog max-w-md");
  const heading = element("h2", "text-heading wrap-anywhere", title);
  heading.id = "ask-title";
  dialog.setAttribute("aria-labelledby", heading.id);
  const form = element("form", "form dialog-actions");
  form.method = "dialog";
  const button = (value, label, classes) => {
    const at = element("button", `btn ${classes}`, label);
    at.value = value;
    form.append(at);
    return at;
  };
  if (!only) button("", "Cancel", "").autofocus = true;
  if (other) button("other", other, "btn-danger");
  button("yes", yes, danger ? "btn-destroy" : "btn-primary");
  dialog.append(heading, element("p", "mt-2 mb-6 wrap-anywhere whitespace-pre-wrap text-muted", text), form);
  document.body.append(dialog);
  dialog.showModal();
  return new Promise((done) => {
    dialog.addEventListener("close", () => {
      dialog.remove();
      done(dialog.returnValue);
    });
  });
}

const expanded = () => document.body.classList.contains("expanded");

// Have the button give the page's console or screen the whole browser page, and take it back. Its
// bar is over it then only while the pointer moves. `isGuests` says whether keys and clicks go to
// the VM: Escape is the VM's then. `covers` says whether the bar would be in the way of an event.
function expander(button, isGuests, changed, covers = () => false) {
  let still = null;
  const stir = (event) => {
    if (event && covers(event)) return;
    document.body.classList.remove("still");
    clearTimeout(still);
    still = setTimeout(() => document.body.classList.add("still"), 2500);
  };
  const expand = (on) => {
    document.body.classList.toggle("expanded", on);
    // As a tab, it has to come out over the page it is in.
    window.frameElement?.classList.toggle("over-all", on);
    button.textContent = on ? "Collapse" : "Expand";
    changed(on);
    stir();
  };
  addEventListener("pointermove", stir);
  addEventListener("pointerdown", stir);
  button.onclick = () => expand(!expanded());
  addEventListener("keydown", (e) => e.key === "Escape" && expanded() && !isGuests() && !document.querySelector("dialog[open]") && expand(false), true);
}

// On a page about one VM: offer to start it with `button` for as long as it is at rest. `isLive`
// says when the page shows it running, and `failed` is told why a start was refused.
function offerStart(button, isLive, failed) {
  const vm = here();
  let starting = false;
  let role = "";
  const look = async () => {
    if (starting || isLive() !== false) return void (button.hidden = !starting);
    const answer = await call("GET", vm.list).catch(() => null);
    const state = answer?.vms.find((v) => v.id === vm.id)?.state;
    if (starting) return;
    role = answer ? await roleIn(answer).catch(() => "") : "";
    if (!may(role, "operator")) return void (button.hidden = true);
    button.hidden = isLive() !== false || (state !== "stopped" && state !== "suspended");
    button.textContent = state === "suspended" ? "Resume" : "Start";
  };
  button.onclick = async () => {
    starting = button.disabled = true;
    button.textContent = "Starting…";
    failed("");
    try {
      await startVm(vm.path, role);
    } catch (e) {
      failed(why(e));
    }
    starting = button.disabled = false;
    look();
  };
  setInterval(look, 2000);
  return look;
}

// Whether a console was refused since the server it is on cannot keep a viewer from typing.
const ONLY_WATCHED = "Your key may only watch, and that server's Atrium is too old to let you do just that. It has to be updated there.";
async function onlyWatched(answer) {
  const list = answer?.ok && (await answer.json().catch(() => null));
  return Boolean(list && !list.role && !may(await roleIn(list).catch(() => "operator"), "operator"));
}
