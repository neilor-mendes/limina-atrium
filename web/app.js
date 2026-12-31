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
    for (const dialog of document.querySelectorAll("dialog[open]")) dialog.close();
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
  part(".open-settings").onclick = () => openSettings(vm());
  part(".force").onclick = async () => {
    const { id, name } = vm();
    const text = "It ends at once, as if its power were cut. What the guest has not saved is lost.";
    if (await ask(`Force ${name} to stop?`, text, "Force Stop", true)) act({ id }, "stop", "Stopping", { force: true });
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
    row.querySelector(".open-settings").hidden = !vm.id;
    const console = row.querySelector(".open-console");
    console.hidden = !vm.id;
    console.href = `/console?vm=${encodeURIComponent(vm.id)}`;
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

function ask(title, text, yes, danger) {
  const dialog = $("ask");
  $("ask-title").textContent = title;
  $("ask-text").textContent = text;
  $("ask-yes").textContent = yes;
  $("ask-yes").classList.toggle("danger", danger);
  dialog.returnValue = "";
  dialog.showModal();
  return new Promise((done) => {
    dialog.addEventListener("close", () => done(dialog.returnValue === "yes"), { once: true });
  });
}

// The Settings dialog: the VM it is for, and its settings as last read.
let editing = null;
let shown = null;

const gb = (bytes) => (bytes < 2 ** 30 ? `${Math.round(bytes / 2 ** 20)} MB` : `${+(bytes / 2 ** 30).toFixed(1)} GB`);

const NOTES = {
  all: "",
  outside: "This VM is suspended. Only its name and SSH port can change until it is resumed and shut down.",
  nothing: "This VM is running. Stop it to change its settings.",
};

async function openSettings(vm) {
  try {
    const answer = await call("GET", `/api/vms/${encodeURIComponent(vm.id)}/settings`);
    editing = vm.id;
    take(answer, true);
    $("settings-error").textContent = "";
    if (!$("settings").open) $("settings").showModal();
  } catch (e) {
    if (e instanceof SignedOut) return show(false);
    failed.set(vm.id, e.message);
    draw();
  }
}

// Show `answer`. What is typed in the fields and not saved stays, unless `fields`.
function take(answer, fields) {
  shown = answer;
  $("settings-title").textContent = answer.name || answer.folder;
  $("settings-note").textContent = NOTES[answer.open];
  $("settings-note").hidden = answer.open === "all";
  $("set-name").placeholder = answer.folder;
  $("hint-cpus").textContent = `this Mac has ${answer.mac.cpus}`;
  $("hint-memory").textContent = answer.mac.memory ? `this Mac has ${gb(answer.mac.memory)}` : "";
  $("free").textContent = answer.mac.free === null ? "" : `${gb(answer.mac.free)} free on the Mac`;
  if (fields) {
    $("set-name").value = answer.name || "";
    $("set-cpus").value = answer.cpus;
    $("set-memory").value = answer.memory;
    $("set-ssh").value = answer.ssh_port ?? "";
    $("set-serial").value = answer.serial_console;
    $("saved").textContent = "";
  }
  for (const at of document.querySelectorAll(".ssh")) at.hidden = answer.ssh_port === null;
  $("disks").replaceChildren(...answer.disks.map(diskRow));
  $("cdroms").replaceChildren(...answer.cdroms.map(cdromRow));
  allow();
}

// Enable what the VM's state lets change.
function allow() {
  const all = shown.open === "all";
  const outside = shown.open !== "nothing";
  for (const at of $("settings").querySelectorAll("input, select, button")) at.disabled = !all;
  $("settings-close").disabled = false;
  for (const id of ["set-name", "set-ssh", "save"]) $(id).disabled = !outside;
  if (shown.ssh_port === null) $("set-ssh").disabled = true;
}

function driveRow(path, detail) {
  const row = $("drive").content.firstElementChild.cloneNode(true);
  row.querySelector(".drive-path").textContent = path;
  row.querySelector(".detail").textContent = detail;
  row.querySelector(".detach").setAttribute("aria-label", `Detach ${path}`);
  return row;
}

function diskRow(disk, index) {
  const parts = [];
  if (disk.size !== null) parts.push(gb(disk.size));
  if (disk.allocated !== null) parts.push(`${gb(disk.allocated)} used on the Mac`);
  if (disk.read_only) parts.push("read-only");
  if (index === 0) parts.push("the VM's first disk, always attached");
  if (disk.fixed && !disk.read_only) parts.push(`cannot be grown: ${disk.fixed}`);
  const row = driveRow(disk.path, parts.join(" · "));
  const grow = row.querySelector(".grow");
  const size = grow.querySelector("input");
  size.setAttribute("aria-label", `New size of ${disk.path}`);
  grow.hidden = disk.fixed !== null;
  grow.onsubmit = async (event) => {
    event.preventDefault();
    const to = size.value.trim();
    const text = "A disk cannot be made smaller again. The guest sees the new space as unused: its partition and file system have to be grown there.";
    if (await ask(`Grow ${disk.path} to ${to}?`, text, "Grow", false)) change({ do: "grow-disk", index, size: to });
  };
  const detach = row.querySelector(".detach");
  detach.hidden = index === 0;
  detach.onclick = async () => {
    if (await ask(`Detach ${disk.path}?`, "The VM starts without it from now on. The image file stays on the Mac.", "Detach", false)) change({ do: "detach-disk", index });
  };
  return row;
}

function cdromRow(cdrom, index) {
  const row = driveRow(cdrom.path, cdrom.problem ? `The VM does not start with it: ${cdrom.problem}` : "");
  row.querySelector(".detail").classList.toggle("error", cdrom.problem !== null);
  row.querySelector(".grow").hidden = true;
  const detach = row.querySelector(".detach");
  detach.textContent = "Detach";
  detach.onclick = () => change({ do: "detach-cdrom", index });
  return row;
}

// Make one change to the VM the dialog is for. Answers whether it was made.
async function change(what) {
  const id = editing;
  $("settings-error").textContent = "";
  $("saved").textContent = "";
  for (const at of $("settings").querySelectorAll("input, select, button")) at.disabled = true;
  $("settings-close").disabled = false;
  const path = `/api/vms/${encodeURIComponent(id)}/settings`;
  let error = null;
  let answer = null;
  try {
    answer = await call("POST", path, { revision: shown.revision, ...what });
  } catch (e) {
    error = e;
    // It may have been refused because it is not as shown any more.
    answer = await call("GET", path).catch(() => null);
  }
  if (error instanceof SignedOut) return show(false), false;
  if (editing !== id) return false;
  if (answer) take(answer, what.do === "set" && !error);
  else allow();
  if (error) {
    $("settings-error").textContent = error instanceof TypeError ? "The server does not answer." : error.message;
    $("settings-error").scrollIntoView({ block: "nearest" });
  }
  refresh();
  return error === null;
}

$("settings-close").onclick = () => $("settings").close();
$("settings").addEventListener("close", () => (editing = null));

$("general").onsubmit = async (event) => {
  event.preventDefault();
  const what = { do: "set", name: $("set-name").value };
  if (shown.ssh_port !== null) what.ssh_port = Number($("set-ssh").value);
  if (shown.open === "all") Object.assign(what, { cpus: Number($("set-cpus").value), memory: $("set-memory").value, serial_console: $("set-serial").value });
  if (await change(what)) $("saved").textContent = "Saved";
};

$("new-disk").onsubmit = (event) => {
  event.preventDefault();
  change({ do: "new-disk", size: $("new-disk-size").value });
};

for (const kind of ["disk", "cdrom"]) {
  $(`attach-${kind}`).onsubmit = async (event) => {
    event.preventDefault();
    const path = $(`attach-${kind}-path`);
    if (await change({ do: `attach-${kind}`, path: path.value.trim() })) path.value = "";
  };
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
