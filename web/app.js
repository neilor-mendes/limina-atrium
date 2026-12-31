// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
"use strict";

const REFRESH_MS = 2000;
const $ = (id) => document.getElementById(id);
const WORDS = {
  stopped: "Stopped",
  suspended: "Suspended",
  running: "Running",
  "paused-disk-full": "Paused: the Mac's disk is full",
  parked: "Suspended, window open on the Mac",
  stopping: "Shutting down",
};

// What is under way or went wrong here, by VM. The server does not know either.
const busy = new Map();
const failed = new Map();
const rows = new Map();
let latest = [];
let timer = 0;
let asking = 0;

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
  throw response.status === 401 ? new SignedOut(message) : new Error(message);
}

function show(signedIn) {
  $("center").hidden = !signedIn;
  $("sign-in").hidden = signedIn;
  clearTimeout(timer);
  if (!signedIn) {
    latest = [];
    failed.clear();
    draw();
    $("key").focus();
  }
}

const size = (mib) => (mib < 1024 ? `${mib} MB` : `${(mib / 1024).toFixed(1)} GB`);

function detail(vm) {
  if (vm.problem) return "";
  const parts = [busy.get(vm.id) || WORDS[vm.state]];
  parts.push(`${vm.cpus} CPUs`, `${vm.memory.replace(/G(iB|B)?$/, " GB")} memory`);
  if (vm.usage) parts.push(`using ${size(vm.usage.held_mib)}, ${(vm.usage.cpu_permille / 10).toFixed(0)}% CPU`);
  if (vm.ssh_port) parts.push(`SSH port ${vm.ssh_port}`);
  else if (vm.address) parts.push(vm.address);
  return parts.join(" · ");
}

function makeRow(key) {
  const row = $("row").content.firstElementChild.cloneNode(true);
  const vm = () => latest.find((v) => keyOf(v) === key);
  const part = (name) => row.querySelector(name);
  part(".start").onclick = () => act(vm(), "start", "Starting");
  part(".stop").onclick = () => act(vm(), "stop", "Shutting down", {});
  part(".force").onclick = async () => {
    const { id, name } = vm();
    if (await confirmForce(name)) act({ id }, "stop", "Stopping", { force: true });
  };
  return row;
}

// Two copies of one bundle share an id, and one that cannot be read has none.
const keyOf = (vm) => `${vm.id}/${vm.name}`;

// Rows are kept from one refresh to the next, so a focused button stays focused.
function draw() {
  const list = $("vms");
  const gone = new Set(rows.keys());
  latest.forEach((vm, i) => {
    const key = keyOf(vm);
    gone.delete(key);
    if (!rows.has(key)) rows.set(key, makeRow(key));
    const row = rows.get(key);
    if (list.children[i] !== row) list.insertBefore(row, list.children[i] || null);
    const set = (name, text) => {
      const at = row.querySelector(name);
      if (at.textContent !== text) at.textContent = text;
    };
    row.dataset.state = vm.state;
    set(".name", vm.name);
    set(".detail", detail(vm));
    set(".error", failed.get(vm.id) || vm.problem || "");
    const atRest = vm.state === "stopped" || vm.state === "suspended";
    const button = (name, shown) => {
      const at = row.querySelector(name);
      at.hidden = !shown || !vm.id;
      at.disabled = busy.has(vm.id);
      return at;
    };
    button(".start", atRest).textContent = vm.state === "suspended" ? "Resume" : "Start";
    button(".stop", vm.state === "running" || vm.state === "paused-disk-full");
    button(".force", !atRest && vm.state !== "parked");
  });
  for (const key of gone) {
    rows.get(key).remove();
    rows.delete(key);
  }
}

async function refresh() {
  clearTimeout(timer);
  const mine = ++asking;
  try {
    const answer = await call("GET", "/api/vms");
    if (mine !== asking) return;
    latest = answer.vms;
    $("server").textContent = answer.server;
    document.title = `${answer.server} – Atrium`;
    $("offline").hidden = true;
    $("empty").hidden = latest.length > 0;
    if ($("center").hidden) show(true);
    draw();
  } catch (e) {
    if (mine !== asking) return;
    if (e instanceof SignedOut) return show(false);
    $("offline").textContent = `Not up to date: ${e instanceof TypeError ? "the server does not answer." : e.message}`;
    $("offline").hidden = false;
    $("center").hidden = false;
    $("sign-in").hidden = true;
  }
  timer = setTimeout(refresh, REFRESH_MS);
}

async function act(vm, verb, words, body) {
  if (busy.has(vm.id)) return;
  busy.set(vm.id, words);
  failed.delete(vm.id);
  draw();
  try {
    await call("POST", `/api/vms/${encodeURIComponent(vm.id)}/${verb}`, body);
  } catch (e) {
    if (e instanceof SignedOut) return show(false);
    failed.set(vm.id, e.message);
  } finally {
    busy.delete(vm.id);
  }
  refresh();
}

function confirmForce(name) {
  const dialog = $("force");
  $("force-title").textContent = `Force ${name} to stop?`;
  dialog.returnValue = "";
  dialog.showModal();
  return new Promise((done) => {
    dialog.addEventListener("close", () => done(dialog.returnValue === "force"), { once: true });
  });
}

$("sign-in-form").onsubmit = async (event) => {
  event.preventDefault();
  $("sign-in-error").textContent = "";
  try {
    await call("POST", "/api/session", { key: $("key").value });
    $("key").value = "";
    refresh();
  } catch (e) {
    $("sign-in-error").textContent = e instanceof TypeError ? "The server does not answer." : e.message;
  }
};

$("sign-out").onclick = async () => {
  await call("DELETE", "/api/session").catch(() => {});
  asking++;
  show(false);
};

refresh();
