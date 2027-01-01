// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
"use strict";

const REFRESH_MS = 2000;
// For another server that does not answer.
const RETRY_MS = 10000;
const $ = (id) => document.getElementById(id);
const WORDS = {
  stopped: "Stopped",
  suspended: "Suspended",
  running: "Running",
  "paused-disk-full": "Paused: the Mac's disk is full",
  parked: "Suspended, window open on the Mac",
  stopping: "Shutting down",
};

let sites = [];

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
  if (signedIn) return;
  for (const dialog of document.querySelectorAll("dialog[open]")) dialog.close();
  for (const site of sites) site.end();
  sites = [];
  $("key").focus();
}

const size = (mib) => (mib < 1024 ? `${mib} MB` : `${(mib / 1024).toFixed(1)} GB`);

// What failed, in words: the browser's own are about JavaScript.
const why = (e) => (e instanceof TypeError ? "The server does not answer." : e.message);

// Two copies of one bundle share an id, and one that cannot be read has none.
const keyOf = (vm) => `${vm.id}/${vm.name}`;

// One Mac's VMs: this server's own, or those of another it passes requests on to.
class Site {
  constructor(server) {
    this.server = server;
    this.base = server ? `/api/servers/${server.id}/vms` : "/api/vms";
    this.vms = [];
    this.rows = new Map();
    // What is under way or went wrong here, by VM. The server does not know either.
    this.busy = new Map();
    this.failed = new Map();
    this.asking = 0;
    this.timer = 0;
    this.element = $("server").content.firstElementChild.cloneNode(true);
    this.part(".server-name").textContent = server ? server.name : "This Mac";
    this.part(".server-address").textContent = server ? server.address : "";
    this.part(".remove-server").hidden = !server;
    this.part(".remove-server").onclick = () => this.remove();
    this.part(".new-vm").onclick = () => openMaking(this);
    $("servers").append(this.element);
    this.refresh();
  }

  part(name) {
    return this.element.querySelector(name);
  }

  end() {
    this.asking = -1;
    clearTimeout(this.timer);
    this.element.remove();
  }

  get name() {
    return this.part(".server-name").textContent;
  }

  path(vm, verb) {
    return `${this.base}/${encodeURIComponent(vm)}/${verb}`;
  }

  async refresh() {
    if (this.asking < 0) return;
    clearTimeout(this.timer);
    const mine = ++this.asking;
    let pause = REFRESH_MS;
    try {
      const answer = await call("GET", this.base);
      if (mine !== this.asking) return;
      this.vms = answer.vms;
      this.part(".server-name").textContent = answer.server;
      this.part(".offline").hidden = true;
      this.part(".empty").hidden = this.vms.length > 0;
      delete this.element.dataset.stale;
      this.draw();
    } catch (e) {
      if (mine !== this.asking) return;
      if (e instanceof SignedOut) return show(false);
      this.part(".offline").textContent = `Not up to date. ${why(e)}`;
      this.part(".offline").hidden = false;
      this.element.dataset.stale = "";
      if (this.server) pause = RETRY_MS;
    }
    this.timer = setTimeout(() => this.refresh(), pause);
  }

  detail(vm) {
    if (vm.problem) return "";
    const parts = [this.busy.get(vm.id) || WORDS[vm.state]];
    parts.push(`${vm.cpus} ${vm.cpus === 1 ? "CPU" : "CPUs"}`, `${vm.memory.replace(/G(iB|B)?$/, " GB").replace(/M(iB|B)?$/, " MB")} memory`);
    if (vm.usage) parts.push(`using ${size(vm.usage.held_mib)}, ${(vm.usage.cpu_permille / 10).toFixed(0)}% CPU`);
    if (vm.ssh_port) parts.push(`SSH port ${vm.ssh_port}`);
    else if (vm.address) parts.push(vm.address);
    return parts.join(" · ");
  }

  makeRow(key) {
    const row = $("row").content.firstElementChild.cloneNode(true);
    const vm = () => this.vms.find((v) => keyOf(v) === key);
    const part = (name) => row.querySelector(name);
    part(".open-settings").onclick = () => openSettings(this, vm());
    part(".start").onclick = () => this.act(vm().id, "start", "Starting");
    part(".stop").onclick = () => this.act(vm().id, "stop", "Shutting down", {});
    part(".force").onclick = async () => {
      const { id, name } = vm();
      const text = "It ends at once, as if its power were cut. What the guest has not saved is lost.";
      if (await ask(`Force ${name} to stop?`, text, "Force Stop", true)) this.act(id, "stop", "Stopping", { force: true });
    };
    return row;
  }

  // Rows are kept from one refresh to the next, so a focused button stays focused.
  draw() {
    const list = this.part(".vms");
    const gone = new Set(this.rows.keys());
    this.vms.forEach((vm, i) => {
      const key = keyOf(vm);
      gone.delete(key);
      if (!this.rows.has(key)) this.rows.set(key, this.makeRow(key));
      const row = this.rows.get(key);
      if (list.children[i] !== row) list.insertBefore(row, list.children[i] || null);
      const set = (name, text) => {
        const at = row.querySelector(name);
        if (at.textContent !== text) at.textContent = text;
      };
      row.dataset.state = vm.state;
      set(".name", vm.name);
      set(".detail", this.detail(vm));
      set(".error", this.failed.get(vm.id) || vm.problem || "");
      const atRest = vm.state === "stopped" || vm.state === "suspended";
      const button = (name, shown) => {
        const at = row.querySelector(name);
        at.hidden = !shown || !vm.id;
        at.disabled = this.busy.has(vm.id);
        return at;
      };
      row.querySelector(".open-settings").hidden = !vm.id;
      const which = new URLSearchParams({ vm: vm.id, ...(this.server && { server: this.server.id }) });
      for (const page of ["screen", "console"]) {
        const link = row.querySelector(`.open-${page}`);
        link.hidden = !vm.id || (page === "screen" && !vm.screen);
        link.href = `/${page}?${which}`;
      }
      button(".start", atRest).textContent = vm.state === "suspended" ? "Resume" : "Start";
      button(".stop", vm.state === "running" || vm.state === "paused-disk-full");
      button(".force", !atRest && vm.state !== "parked");
    });
    for (const key of gone) {
      this.rows.get(key).remove();
      this.rows.delete(key);
    }
  }

  fail(id, message) {
    this.failed.set(id, message);
    this.draw();
  }

  async act(id, verb, words, body) {
    if (this.busy.has(id)) return;
    this.busy.set(id, words);
    this.failed.delete(id);
    this.draw();
    try {
      await call("POST", this.path(id, verb), body);
    } catch (e) {
      if (e instanceof SignedOut) return show(false);
      this.failed.set(id, why(e));
    } finally {
      this.busy.delete(id);
    }
    this.draw();
    this.refresh();
  }

  async remove() {
    const text = "Its VMs are not touched. The key this Atrium has for it is deleted here; revoke it on that Mac too if nothing else uses it.";
    if (!(await ask(`Remove ${this.server.name}?`, text, "Remove", false))) return;
    try {
      await call("DELETE", `/api/servers/${this.server.id}`);
      sites = sites.filter((s) => s !== this);
      this.end();
    } catch (e) {
      if (e instanceof SignedOut) return show(false);
      this.part(".offline").textContent = why(e);
      this.part(".offline").hidden = false;
    }
  }
}

// Show this Mac and the servers added to it, if the browser is signed in.
async function begin() {
  try {
    const servers = await call("GET", "/api/servers");
    for (const site of sites) site.end();
    show(true);
    sites = [null, ...servers].map((server) => new Site(server));
  } catch (e) {
    if (e instanceof SignedOut) return show(false);
    $("sign-in").hidden = false;
    $("sign-in-error").textContent = why(e);
  }
}

function ask(title, text, yes, danger) {
  const dialog = $("ask");
  $("ask-title").textContent = title;
  $("ask-text").textContent = text;
  $("ask-yes").textContent = yes;
  $("ask-yes").classList.toggle("btn-danger", danger);
  dialog.returnValue = "";
  dialog.showModal();
  return new Promise((done) => {
    dialog.addEventListener("close", () => done(dialog.returnValue === "yes"), { once: true });
  });
}

// The Settings dialog: the site and id of the VM it is for, and its settings as last read.
let editing = null;
let shown = null;

const gb = (bytes) => (bytes < 2 ** 30 ? `${Math.round(bytes / 2 ** 20)} MB` : `${+(bytes / 2 ** 30).toFixed(1)} GB`);

const NOTES = {
  all: "",
  outside: "This VM is suspended. Only its name and SSH port can change until it is resumed and shut down.",
  nothing: "This VM is running. Stop it to change its settings.",
};

async function openSettings(site, vm) {
  try {
    const answer = await call("GET", site.path(vm.id, "settings"));
    editing = { site, id: vm.id };
    take(answer, true);
    $("settings-error").textContent = "";
    if (!$("settings").open) $("settings").showModal();
  } catch (e) {
    if (e instanceof SignedOut) return show(false);
    site.fail(vm.id, why(e));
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
    $("set-window").checked = answer.window;
    $("set-screen").checked = answer.screen;
    windowless();
    $("saved").textContent = "";
  }
  for (const at of document.querySelectorAll(".ssh")) at.hidden = answer.ssh_port === null;
  $("disks").replaceChildren(...answer.disks.map(diskRow));
  $("cdroms").replaceChildren(...answer.cdroms.map(cdromRow));
  allow();
}

// A window has a screen of its own.
function windowless() {
  for (const at of document.querySelectorAll(".windowless")) at.hidden = $("set-window").checked;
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
  const grow = row.querySelector(".resize-disk");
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
  row.querySelector(".detail").toggleAttribute("data-problem", cdrom.problem !== null);
  row.querySelector(".resize-disk").hidden = true;
  const detach = row.querySelector(".detach");
  detach.textContent = "Detach";
  detach.onclick = () => change({ do: "detach-cdrom", index });
  return row;
}

// Make one change to the VM the dialog is for. Answers whether it was made.
async function change(what) {
  const mine = editing;
  $("settings-error").textContent = "";
  $("saved").textContent = "";
  for (const at of $("settings").querySelectorAll("input, select, button")) at.disabled = true;
  $("settings-close").disabled = false;
  const path = mine.site.path(mine.id, "settings");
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
  if (editing !== mine) return false;
  if (answer) take(answer, what.do === "set" && !error);
  else allow();
  if (unsaved()) $("saved").textContent = "Not saved yet";
  if (error) {
    $("settings-error").textContent = why(error);
    $("settings-error").scrollIntoView({ block: "nearest" });
  }
  mine.site.refresh();
  return error === null;
}

// The settings as typed, in the words of a change; what the VM's state does not let change is left out.
function typed() {
  const what = { name: $("set-name").value };
  if (shown.ssh_port !== null) what.ssh_port = Number($("set-ssh").value);
  if (shown.open === "all") Object.assign(what, { cpus: Number($("set-cpus").value), memory: $("set-memory").value, serial_console: $("set-serial").value, window: $("set-window").checked, screen: $("set-screen").checked });
  return what;
}

const unsaved = () => shown.open !== "nothing" && Object.entries(typed()).some(([key, value]) => value !== (shown[key] ?? ""));

// Disks change at once and these do not, so say so, and do not drop them in silence.
$("general").oninput = () => {
  windowless();
  $("saved").textContent = unsaved() ? "Not saved yet" : "";
};

async function closeSettings() {
  const text = "What you changed above the disks has not been saved, and the VM does not use it.";
  if (!unsaved() || (await ask("Close without saving?", text, "Discard Changes", true))) $("settings").close();
}
$("settings-close").onclick = closeSettings;
$("settings").addEventListener("cancel", (event) => {
  // Also heard from the question opened over it.
  if (event.target !== $("settings")) return;
  event.preventDefault();
  closeSettings();
});
$("settings").addEventListener("close", () => (editing = null));

$("general").onsubmit = async (event) => {
  event.preventDefault();
  const what = { do: "set", ...typed() };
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

$("delete-vm").onsubmit = async (event) => {
  event.preventDefault();
  const mine = editing;
  const text = `It goes to the Trash on ${mine.site.name} with the disks in its folder; images elsewhere stay where they are. The space is free again once the Trash is emptied there.`;
  if (!(await ask(`Delete ${$("settings-title").textContent}?`, text, "Move to Trash", true)) || editing !== mine) return;
  $("settings-error").textContent = "";
  try {
    await call("POST", mine.site.path(mine.id, "delete"));
    $("settings").close();
  } catch (e) {
    if (e instanceof SignedOut) return show(false);
    $("settings-error").textContent = why(e);
    $("settings-error").scrollIntoView({ block: "nearest" });
  }
  mine.site.refresh();
};

// The New VM dialog: the site to make it on.
let making = null;

async function openMaking(site) {
  let means;
  try {
    means = await call("GET", `${site.base}/new`);
  } catch (e) {
    if (e instanceof SignedOut) return show(false);
    site.part(".offline").textContent = why(e);
    site.part(".offline").hidden = false;
    return;
  }
  making = site;
  const { mac, images } = means;
  $("making-form").reset();
  $("making-error").textContent = "";
  $("making-title").textContent = `New VM on ${site.name}`;
  // Leave the Mac half of what it has.
  $("new-cpus").value = Math.max(1, Math.min(4, mac.cpus / 2));
  $("new-memory").value = mac.memory && mac.memory < 8 * 2 ** 30 ? "2G" : "4G";
  $("new-size").value = "32G";
  $("new-hint-cpus").textContent = `this Mac has ${mac.cpus}`;
  $("new-hint-memory").textContent = mac.memory ? `this Mac has ${gb(mac.memory)}` : "";
  $("new-hint-size").textContent = `takes room as the guest fills it${mac.free === null ? "" : `; ${gb(mac.free)} free now`}`;
  const choices = images.map((name) => new Option(name, `image:${name}`));
  $("new-installer").replaceChildren(...choices, new Option("Another ISO on that Mac…", "path"), new Option("Nothing yet", "none"));
  $("new-installer").onchange();
  $("making").showModal();
}

$("new-installer").onchange = () => {
  const other = $("new-installer").value === "path";
  for (const at of document.querySelectorAll(".new-path")) at.hidden = !other;
  $("new-path").required = other;
};
$("making-cancel").onclick = () => $("making").close();

$("making-form").onsubmit = async (event) => {
  event.preventDefault();
  const site = making;
  const from = $("new-installer").value;
  const installer = from === "none" ? null : from === "path" ? { path: $("new-path").value.trim() } : { image: from.slice("image:".length) };
  const vm = { name: $("new-name").value, cpus: Number($("new-cpus").value), memory: $("new-memory").value, disk: $("new-size").value, window: $("new-window").checked, installer };
  $("making-error").textContent = "";
  $("making-go").disabled = true;
  try {
    await call("POST", `${site.base}/new`, vm);
    $("making").close();
  } catch (e) {
    if (e instanceof SignedOut) return show(false);
    $("making-error").textContent = why(e);
  } finally {
    $("making-go").disabled = false;
  }
  site.refresh();
};

// Adding a server: first its fingerprint, for the user to compare, then the key.
let looked = null;

function compare(found) {
  looked = found;
  $("adding-compare").hidden = !found;
  $("adding-fingerprint").textContent = found ? found.fingerprint : "";
  $("adding-go").textContent = found ? "They Match: Add" : "Continue";
}

$("add-server").onclick = () => {
  $("adding-form").reset();
  $("adding-error").textContent = "";
  compare(null);
  $("adding").showModal();
};
$("adding-cancel").onclick = () => $("adding").close();
$("adding").addEventListener("close", () => ($("adding-key").value = ""));
$("adding-address").oninput = () => compare(null);

$("adding-form").onsubmit = async (event) => {
  event.preventDefault();
  $("adding-error").textContent = "";
  $("adding-go").disabled = true;
  try {
    if (!looked) {
      const address = $("adding-address").value;
      const found = await call("POST", "/api/servers/look", { address });
      if ($("adding-address").value === address) compare(found);
    } else {
      const server = await call("POST", "/api/servers", { ...looked, key: $("adding-key").value });
      sites.push(new Site(server));
      $("adding").close();
    }
  } catch (e) {
    if (e instanceof SignedOut) return show(false);
    $("adding-error").textContent = why(e);
  } finally {
    $("adding-go").disabled = false;
  }
};

$("sign-in-form").onsubmit = async (event) => {
  event.preventDefault();
  $("sign-in-error").textContent = "";
  try {
    await call("POST", "/api/session", { key: $("key").value });
    $("key").value = "";
    begin();
  } catch (e) {
    $("sign-in-error").textContent = why(e);
  }
};

$("sign-out").onclick = async () => {
  await call("DELETE", "/api/session").catch(() => {});
  show(false);
};

begin();
