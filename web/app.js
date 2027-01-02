// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// The main page: what the servers say, kept up to date, and what is asked of them. view.js shows it.
"use strict";

const REFRESH_MS = 2000;
// For another server that does not answer.
const RETRY_MS = 10000;
// What a Mac has changes slowly, and is asked for apart.
const MEANS_MS = 30000;

let sites = [];
// The name and role of the key signed in with.
let me = { name: "", role: "viewer" };
const picked = new Set();
// The tags a list of VMs is narrowed to.
const only = new Set();
const shut = new Set();
let find = "";

function show(signedIn) {
  $("center").hidden = !signedIn;
  $("sign-in").hidden = signedIn;
  if (signedIn) return;
  for (const dialog of document.querySelectorAll("dialog[open]")) dialog.close();
  for (const site of sites) site.end();
  sites = [];
  clearTimeout(tasksTimer);
  tasks = { revision: 0, list: [] };
  $("tasks").replaceChildren();
  keys = { list: null, error: "", at: -Infinity };
  // With its tab, which may be typing into a VM.
  $("main").replaceChildren();
  $("key").focus();
}

// One Mac's VMs: this server's own, or those of another it passes requests on to.
class Site {
  constructor(server) {
    this.server = server;
    this.id = server ? server.id : "here";
    this.base = vmsOf(server?.id);
    this.name = server ? server.name : "This Mac";
    this.address = server ? server.address : "";
    this.vms = [];
    this.role = "viewer";
    this.ours = may(me.role, "administrator");
    this.ready = false;
    this.offline = "";
    this.mac = null;
    this.images = null;
    this.isos = null;
    // What is under way or went wrong here, by VM. The server does not know either.
    this.busy = new Map();
    this.failed = new Map();
    this.asking = 0;
    this.timer = 0;
    this.meansAt = -Infinity;
    this.refresh();
  }

  end() {
    this.asking = -1;
    clearTimeout(this.timer);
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
      // One from before roles does not say what it lets its key do.
      this.role = answer.role || me.role;
      this.vms = answer.vms.map((vm) => ({ ...vm, role: this.role }));
      this.name = answer.server;
      this.offline = "";
      this.ready = true;
      if (performance.now() - this.meansAt > MEANS_MS) this.look();
    } catch (e) {
      if (mine !== this.asking) return;
      if (e instanceof SignedOut) return show(false);
      this.offline = why(e);
      if (this.server) pause = RETRY_MS;
    }
    this.timer = setTimeout(() => this.refresh(), pause);
    draw();
  }

  // What the Mac has for VMs.
  async look() {
    this.meansAt = performance.now();
    const means = await call("GET", `${this.base}/new`).catch(() => null);
    if (!means || this.asking < 0) return;
    this.mac = means.mac;
    this.images = means.images;
    this.isos = means.isos;
    draw();
  }

  async act(id, verb, words, body) {
    if (this.busy.has(id)) return;
    this.busy.set(id, words);
    this.failed.delete(id);
    draw();
    setTimeout(lookTasks, 150);
    try {
      await (verb === "start" ? startVm((to) => this.path(id, to), this.role) : call("POST", this.path(id, verb), body));
    } catch (e) {
      if (e instanceof SignedOut) return show(false);
      this.failed.set(id, why(e));
    } finally {
      this.busy.delete(id);
    }
    if (this.asking < 0) return;
    lookTasks();
    draw();
    this.refresh();
  }

  async remove() {
    const text = "Its VMs are not touched. The key this Atrium has for it is deleted here; revoke it on that Mac too if nothing else uses it.";
    if (!(await ask(`Remove ${this.name}?`, text, "Remove", { danger: true }))) return;
    try {
      await call("DELETE", `/api/servers/${this.server.id}`);
      sites = sites.filter((s) => s !== this);
      this.end();
      location.hash = "#all/overview";
      draw();
    } catch (e) {
      if (e instanceof SignedOut) return show(false);
      this.offline = why(e);
      draw();
    }
  }
}

// Where the page is, as its address says: `#all/…`, `#server/<id>/…` or `#vm/<server>/<id>/…`.
function routeOf(hash) {
  const [kind, ...rest] = hash.replace(/^#/, "").split("/").map((part) => {
    try {
      return decodeURIComponent(part);
    } catch {
      return "";
    }
  });
  if (kind === "keys" || kind === "log") return { kind, tab: "" };
  if (kind === "server") return { kind, site: rest[0], tab: rest[1] || "summary" };
  if (kind === "vm") return { kind, site: rest[0], vm: rest[1], tab: rest[2] === "settings" ? "hardware" : rest[2] || "summary", section: rest[3] };
  return { kind: "all", tab: rest[0] === "vms" ? "vms" : "overview" };
}
let hash = location.hash;
let route = routeOf(hash);

const siteOf = (id) => sites.find((site) => site.id === id);
const vmOf = (site, id) => site?.vms.find((vm) => (vm.id || `~${vm.name}`) === id);
// The site and VM a button names.
function namedBy(at) {
  const [, site, id] = /^([^/]*)\/(.*)$/s.exec(at.dataset.vm);
  return [siteOf(site), vmOf(siteOf(site), id)];
}

// The settings of the VM whose summary is shown: its drives, network and the like.
let detail = { key: "", settings: null, at: -Infinity };
async function look(site, vm) {
  const key = named(site, vm);
  if (detail.key !== key) detail = { key, settings: null, at: -Infinity };
  if (!vm.id || vm.problem || performance.now() - detail.at < 10000) return;
  detail.at = performance.now();
  const settings = await call("GET", site.path(vm.id, "settings")).catch(() => null);
  if (detail.key !== key || !settings) return;
  detail.settings = settings;
  draw();
}

// The snapshots or the backups of the VM whose tab is shown, as its server answers them.
let shots = { key: "", what: "", list: null, error: "", at: -Infinity };
async function lookShots(site, vm, what, now = false) {
  const key = `${what} ${named(site, vm)}`;
  if (shots.key !== key) shots = { key, what, list: null, error: "", at: -Infinity };
  if (!vm.id || (!now && performance.now() - shots.at < (shots.list?.doing != null ? 900 : 5000))) return;
  shots.at = performance.now();
  try {
    const list = await call("GET", site.path(vm.id, what));
    if (shots.key === key) {
      shots.list = list;
      // One being made is followed more closely than the rest of the page.
      if (list.doing != null) setTimeout(draw, 1000);
    }
  } catch (e) {
    if (e instanceof SignedOut) return show(false);
    if (shots.key === key && !shots.list) shots.error = e.message.endsWith(" 404.") ? `The Atrium of ${site.name} is too old for ${what}. Update it there.` : why(e);
  }
  draw();
}

// Ask something about the VM's snapshots or backups, and say there what came of it. Answers whether
// it was done.
async function aboutShots(site, vm, verb, words, body) {
  const { key, what } = shots;
  if (site.busy.has(vm.id)) return false;
  site.busy.set(vm.id, words);
  shots.error = "";
  draw();
  setTimeout(lookTasks, 150);
  let error = "";
  try {
    await call("POST", site.path(vm.id, verb), body);
  } catch (e) {
    if (e instanceof SignedOut) return show(false);
    error = why(e);
  } finally {
    site.busy.delete(vm.id);
  }
  if (shots.key === key) {
    shots.error = error;
    lookShots(site, vm, what, true);
  }
  // Its settings may be others now.
  detail.at = -Infinity;
  lookTasks();
  site.refresh();
  return !error;
}
const shotOf = (at) => shots.list.find((shot) => shot.id === at.dataset.shot);
async function goBack(at) {
  const [[site, vm], shot] = [namedBy(at), shotOf(at)];
  const text = `Its disks and settings become what they were then. How they are now is kept as another snapshot, so this can be undone.`;
  if (await ask(`Go back to ${shot.name}?`, text, "Go Back")) aboutShots(site, vm, `snapshots/${shot.id}/restore`, "Going back");
}
async function dropShot(at) {
  const [[site, vm], shot] = [namedBy(at), shotOf(at)];
  const text = "The VM stays as it is, and can no longer be taken back to this. This cannot be undone.";
  if (await ask(`Delete the snapshot ${shot.name}?`, text, "Delete", { danger: true })) aboutShots(site, vm, `snapshots/${shot.id}/delete`, "Deleting a snapshot");
}

// Backups: the dialog's site and VM, and what the VM's schedule says in words.
const DAYS = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
const SHUTDOWN = (name) => `If ${name} is running then, it is shut down, copied and started again. Whoever uses it is cut off, and what programs in it have not saved can be lost. It is usually back within a minute or two.`;
let planning = null;
function openPlanning(at) {
  planning = namedBy(at);
  const [site, vm] = planning;
  const now = shots.list.schedule;
  $("planning-title").textContent = `Backups of ${vm.name}`;
  $("planning-error").textContent = "";
  $("planning-every").value = String(now?.weekday ?? "");
  $("planning-at").value = now ? clockOf(now) : "02:00";
  $("planning-keep").value = now?.keep ?? 7;
  $("planning-folder").value = now?.folder ?? "";
  $("planning-folder-label").textContent = `Folder on ${site.name}`;
  $("planning-shutdown").textContent = SHUTDOWN(vm.name);
  $("planning-go").disabled = false;
  $("planning").showModal();
}
async function backUpNow(at) {
  const [site, vm] = namedBy(at);
  const up = isUp(vm);
  const text = `${vm.name} is running. It is shut down now, copied and started again. Whoever uses it is cut off, and what programs in it have not saved can be lost. It is usually back within a minute or two.`;
  if (up && !(await ask(`Shut down ${vm.name} to back it up?`, text, "Shut Down and Back Up"))) return;
  aboutShots(site, vm, "backups/now", "Backing up", { shut_down: up });
}
async function endBackups(at) {
  const [site, vm] = namedBy(at);
  const text = `${vm.name} is no longer backed up. The backups there are stay in their folder, and are listed here again once you schedule others in the same one.`;
  if (await ask("Turn off backups?", text, "Turn Off", { danger: true })) aboutShots(site, vm, "backups/end", "Turning off backups");
}
const backupOf = (at) => shots.list.backups.find((one) => one.id === at.dataset.shot);
async function goToBackup(at) {
  const [[site, vm], one] = [namedBy(at), backupOf(at)];
  const text = "Its disks and settings become what they were then. How they are now is kept as a snapshot, so this can be undone.";
  if (await ask(`Go back to the backup of ${dateOf(one.taken)}?`, text, "Go Back")) aboutShots(site, vm, `backups/${one.id}/restore`, "Going back");
}
// The dialog for a VM made out of a backup: the site, the VM and the backup.
let renewing = null;
function openRenewing(at) {
  const [site, vm] = namedBy(at);
  renewing = [site, vm, backupOf(at)];
  $("renewing-error").textContent = "";
  $("renewing-go").disabled = false;
  $("renewing-note").textContent = `It has the disks and settings ${vm.name} had on ${dateOf(renewing[2].taken)}, and a network address of its own. ${vm.name} stays as it is.`;
  $("renewing-name").value = freeName(site, `${vm.name}-restored`);
  $("renewing").showModal();
  $("renewing-name").select();
}
async function dropBackup(at) {
  const [[site, vm], one] = [namedBy(at), backupOf(at)];
  if (await ask(`Delete the backup of ${dateOf(one.taken)}?`, "The VM stays as it is. This cannot be undone.", "Delete", { danger: true })) aboutShots(site, vm, `backups/${one.id}/delete`, "Deleting a backup");
}

let taking = null;
function openTaking(at) {
  taking = namedBy(at);
  $("taking-title").textContent = `Snapshot of ${taking[1].name}`;
  $("taking-name").value = new Date().toLocaleString([], { day: "numeric", month: "short", hour: "2-digit", minute: "2-digit" });
  $("taking").showModal();
  $("taking-name").select();
}

// What was used over the span chosen, by a VM or by all of a server's.
let span = "hour";
const tables = new Set();
let spent = { key: "", usage: null, at: -Infinity };
async function lookUsage(site, vm) {
  const key = `${vm ? named(site, vm) : site.id} ${span}`;
  // The other span's stays until this one's is here.
  if (spent.key !== key) spent = { key, usage: spent.key.split(" ")[0] === key.split(" ")[0] ? spent.usage : null, at: -Infinity };
  if (site.offline || (vm && (!vm.id || vm.problem)) || performance.now() - spent.at < 30000) return;
  spent.at = performance.now();
  // An older Atrium there does not know it, and then there are no charts.
  const usage = await call("GET", vm ? site.path(vm.id, `usage/${span}`) : `${site.base}/usage/${span}`).catch(() => null);
  if (spent.key !== key || !usage) return;
  spent.usage = usage;
  draw();
}

// The line that reads a chart: where the pointer or the arrow keys are.
let reading = null;
function read() {
  for (const plot of document.querySelectorAll("[data-plot]")) {
    const { list, from, span: all, step, top, words } = plots.get(plot.dataset.plot);
    const i = reading?.id === plot.dataset.plot ? list.findIndex((p) => p[0] === reading.at) : -1;
    const [cross, tip] = [plot.querySelector(".cross"), plot.querySelector(".tip")];
    cross.hidden = tip.hidden = i < 0;
    if (i < 0) continue;
    const [at, value] = list[i];
    const x = Math.min(1, Math.max(0, (at + step / 2 - from) / all)) * plot.clientWidth;
    cross.style.left = `${x}px`;
    tip.replaceChildren(h("b", { class: "font-semibold text-ink" }, words(value)), ` at ${clock(at)}`);
    tip.style.left = `${Math.min(Math.max(0, x - tip.offsetWidth / 2), plot.clientWidth - tip.offsetWidth)}px`;
    tip.style.top = value / top > 0.6 ? "auto" : "";
    tip.style.bottom = value / top > 0.6 ? "4px" : "";
  }
}
$("main").addEventListener("pointermove", (event) => {
  const plot = event.target.closest("[data-plot]");
  if (!plot && !reading) return;
  reading = null;
  if (plot) {
    const { list, from, span: all, step } = plots.get(plot.dataset.plot);
    const box = plot.getBoundingClientRect();
    const at = from + ((event.clientX - box.left) / box.width) * all - step / 2;
    reading = { id: plot.dataset.plot, at: list.reduce((best, p) => (Math.abs(p[0] - at) < Math.abs(best - at) ? p[0] : best), list[0][0]) };
  }
  read();
});
addEventListener("resize", read);
$("main").addEventListener("pointerleave", () => ((reading = null), read()));
$("main").addEventListener("focusout", () => ((reading = null), read()));
$("main").addEventListener("keydown", (event) => {
  const plot = event.target.closest("[data-plot]");
  const by = { ArrowLeft: -1, ArrowRight: 1 }[event.key];
  if (!plot || !by) return;
  event.preventDefault();
  const { list } = plots.get(plot.dataset.plot);
  const i = reading?.id === plot.dataset.plot ? list.findIndex((p) => p[0] === reading.at) + by : list.length - 1;
  reading = { id: plot.dataset.plot, at: list[Math.min(Math.max(i, 0), list.length - 1)][0] };
  read();
});

// What was asked through this Atrium, here and of other servers.
let tasks = { revision: 0, list: [] };
let tasksTimer = 0;
// On a small window they would leave little of the page.
let tasksOpen = (localStorage.getItem("tasks") || (innerHeight < 800 || innerWidth < 640 ? "shut" : "open")) === "open";
async function lookTasks() {
  clearTimeout(tasksTimer);
  const answer = await call("GET", `/api/tasks/${tasks.revision}`).catch(() => null);
  clearTimeout(tasksTimer);
  if (!sites.length) return;
  tasksTimer = setTimeout(lookTasks, REFRESH_MS);
  if (!answer?.tasks) return;
  tasks = { revision: answer.revision, list: answer.tasks };
  drawTasks();
}
// What a task was done to, and on which server.
function nameOfTask(task) {
  const site = task.server ? siteOf(task.server) : sites[0];
  const name = task.name || site?.vms.find((vm) => vm.id === task.vm)?.name || (task.vm ? "" : task.server_name);
  return [name || "—", task.server_name || site?.name || "—"];
}

function drawTasks() {
  patch($("tasks"), h("div", null, tasksPanel(tasks.list, tasksOpen, nameOfTask, may(me.role, "administrator"))));
}

// The log, as far back as was asked for.
let log = { entries: null, more: false, error: "", find: "", at: -Infinity };
async function lookLog(older = false) {
  if (!older && performance.now() - log.at < 10000) return;
  const mine = log;
  mine.at = performance.now();
  const last = older && mine.entries.at(-1).id;
  try {
    const { entries, more } = await call("GET", `/api/log?find=${encodeURIComponent(mine.find)}${older ? `&before=${last}` : ""}`);
    if (older) Object.assign(mine, { entries: [...mine.entries, ...entries], more });
    // The newest are looked for again; those shown before them stay.
    else {
      const from = entries.at(-1)?.id ?? 0;
      const before = (mine.entries || []).filter((one) => one.id < from);
      Object.assign(mine, { entries: [...entries, ...before], more: before.length ? mine.more : more });
    }
    mine.error = "";
  } catch (e) {
    if (e instanceof SignedOut) return show(false);
    mine.error = why(e);
  }
  if (log === mine) draw();
}
$("main").addEventListener("input", (event) => {
  if (event.target.dataset.find !== "log") return;
  const find = event.target.value.trim();
  clearTimeout(log.wait);
  log = { ...log, find, at: performance.now(), wait: setTimeout(() => ((log.entries = null), (log.at = -Infinity), lookLog()), 250) };
});

// The keys there are, looked at again now and then: a terminal can change them too.
let keys = { list: null, error: "", at: -Infinity };
async function lookKeys(now = false) {
  if (!now && performance.now() - keys.at < 5000) return;
  keys.at = performance.now();
  try {
    const list = await call("GET", "/api/keys");
    keys = { ...keys, list, error: "" };
  } catch (e) {
    if (e instanceof SignedOut) return show(false);
    keys.error = why(e);
  }
  draw();
}

// What takes a server's disk space.
let room = { key: "", space: null, error: "", at: -Infinity };
async function lookRoom(site, now = false) {
  if (room.key !== site.id) room = { key: site.id, space: null, error: "", at: -Infinity };
  if (site.offline || (!now && performance.now() - room.at < 15000)) return;
  const asked = room;
  room.at = performance.now();
  try {
    asked.space = await call("GET", `${site.base}/storage`);
    asked.error = "";
  } catch (e) {
    if (e instanceof SignedOut) return show(false);
    asked.error = e.message.endsWith(" 404.") ? `The Atrium of ${site.name} is too old to say what takes space. Update it there.` : why(e);
  }
  draw();
}

// The ISOs on their way from this page to a server: {id, site, name, size, sent, error}.
let uploads = [];
let lastUpload = 0;
function pickImage(at) {
  const input = $("iso-file");
  input.value = "";
  input.onchange = () => input.files[0] && upload(siteOf(at.dataset.site), input.files[0]);
  input.click();
}
const wait = (ms) => new Promise((done) => setTimeout(done, ms));
async function sendPiece(path, bytes) {
  for (let tries = 1; ; tries++) {
    let answer = null;
    try {
      answer = await fetch(path, { method: "PUT", headers: { "content-type": "application/octet-stream" }, body: bytes });
    } catch (e) {
      // A connection that broke may be back, but a file that changed or is gone is not.
      if (tries >= 8) throw new Error("The connection broke.");
    }
    if (answer?.ok) return;
    if (answer && (answer.status !== 502 || tries >= 8)) {
      const said = await answer.json().catch(() => ({}));
      const message = said.error || `The server answered ${answer.status}.`;
      throw answer.status === 401 ? new SignedOut(message) : new Error(message);
    }
    await wait(1000 * tries);
  }
}
async function upload(site, file) {
  const one = { id: String(++lastUpload), site, name: file.name, size: file.size, sent: 0, error: "" };
  uploads = [...uploads.filter((other) => !(other.error && other.site === site && other.name === file.name)), one];
  draw();
  let path = "";
  const going = () => uploads.includes(one);
  try {
    const { uploading, piece } = await call("POST", `${site.base}/images`, { name: file.name, size: file.size });
    path = `${site.base}/images/${uploading}`;
    lookTasks();
    for (let n = 0; n * piece < file.size && going(); n++) {
      const bytes = await file.slice(n * piece, (n + 1) * piece).arrayBuffer().catch(() => {
        throw new Error("The file could not be read.");
      });
      await sendPiece(`${path}/pieces/${n}`, bytes);
      one.sent = Math.min(file.size, (n + 1) * piece);
      draw();
    }
    await call("POST", `${path}/end`, { done: going() });
    uploads = uploads.filter((other) => other !== one);
  } catch (e) {
    if (path) call("POST", `${path}/end`, { done: false }).catch(() => {});
    one.error = e.message.endsWith(" 404.") || e.message.endsWith(" 405.") ? `The Atrium of ${site.name} is too old to take images. Update it there.` : why(e);
    if (e instanceof SignedOut) show(false);
  }
  await site.look();
  draw();
  lookTasks();
}
const stopUpload = (at) => {
  uploads = uploads.filter((one) => one.id !== at.dataset.upload);
  draw();
};
addEventListener("beforeunload", (event) => uploads.some((one) => !one.error) && event.preventDefault());
async function dropImage(at) {
  const [site, name] = [siteOf(at.dataset.site), at.dataset.image];
  if (!(await ask(`Delete ${name}?`, `It is deleted from ${site.name}, and no longer offered for new VMs. This cannot be undone.`, "Delete", { danger: true }))) return;
  try {
    await call("POST", `${site.base}/images/delete`, { name });
  } catch (e) {
    if (e instanceof SignedOut) return show(false);
    await ask(`${name} was not deleted`, why(e), "OK", { only: true });
  }
  await site.look();
  lookTasks();
}
async function forgetImages(at) {
  const site = siteOf(at.dataset.site);
  const text = `This frees ${gb(room.space.images.bytes)}. The VMs there are stay as they are. The next new VM with a system on it takes longer, as its image is downloaded again.`;
  if (!(await ask("Delete the downloaded images?", text, "Delete", { danger: true }))) return;
  try {
    await call("POST", `${site.base}/storage/forget-images`);
  } catch (e) {
    if (e instanceof SignedOut) return show(false);
    room.error = why(e);
    draw();
    return lookTasks();
  }
  lookRoom(site, true);
  lookTasks();
}

// What a server's Mac notifies of.
let alerts = { key: "", choice: null, error: "", said: "", at: -Infinity };
async function aboutAlerts(site, does) {
  const asked = alerts;
  asked.at = performance.now();
  try {
    await does(asked);
    asked.error = "";
  } catch (e) {
    if (e instanceof SignedOut) return show(false);
    asked.error = e.message.endsWith(" 404.") || e.message.endsWith(" 405.") ? `The Atrium of ${site.name} is too old to notify. Update it there.` : why(e);
  }
  draw();
}
function lookAlerts(site) {
  if (alerts.key !== site.id) alerts = { key: site.id, choice: null, error: "", said: "", at: -Infinity };
  if (site.offline || performance.now() - alerts.at < 15000) return;
  aboutAlerts(site, async (now) => (now.choice = await call("GET", `${site.base}/alerts`)));
}
async function testAlert(at) {
  const site = siteOf(at.dataset.site);
  alerts.said = "";
  await aboutAlerts(site, async (now) => {
    await call("POST", `${site.base}/alerts/test`);
    now.said = `Sent to ${site.name}.`;
  });
  lookTasks();
}
$("main").addEventListener("change", async (event) => {
  const kind = event.target.dataset.alert;
  if (!kind) return;
  const site = siteOf(route.site);
  await aboutAlerts(site, async (now) => (now.choice = await call("POST", `${site.base}/alerts`, { ...now.choice, [kind]: event.target.checked })));
  lookTasks();
});

function gone(what, text) {
  return [head({ glyph: "alert", title: what, state: "", tabs: [], to: () => "" }), scroll("gone", h("div", { class: "panel grid justify-items-start gap-3 p-4" }, h("p", null, text), h("a", { class: "btn", href: "#all/overview" }, "All Servers")))];
}

const over = () => ({ usage: spent.usage, span, tables, shots, room, only, alerts, uploads });
// Only where there are charts to show it.
function lookUsageOf(site) {
  const vm = route.kind === "vm" ? vmOf(site, route.vm) : null;
  if (route.tab === "summary" && (route.kind === "server" || vm)) lookUsage(site, vm);
}

function page() {
  if (route.kind === "all") return ["Atrium", allPage(sites, route, picked, only)];
  if (route.kind === "keys") {
    if (!may(me.role, "administrator")) return ["Atrium", gone("Not for this key", "Keys are managed with an administrator's.")];
    lookKeys();
    return ["Keys – Atrium", keysPage(keys.list, keys.error)];
  }
  if (route.kind === "log") {
    if (!may(me.role, "administrator")) return ["Atrium", gone("Not for this key", "The log is read with an administrator's.")];
    lookLog();
    return ["Log – Atrium", logPage(log, nameOfTask)];
  }
  const site = siteOf(route.site);
  if (!site) return ["Atrium", gone("No such server", "It is not one of this Atrium's servers, or was removed.")];
  lookUsageOf(site);
  if (route.kind === "server" && route.tab === "storage" && site.ready) lookRoom(site);
  if (route.kind === "server" && route.tab === "alerts" && site.ready && may(site.role, "administrator")) lookAlerts(site);
  if (route.kind === "server") return [`${site.name} – Atrium`, serverPageOf(site, route, picked, over())];
  const vm = vmOf(site, route.vm);
  if (!vm && !site.ready && !site.offline) return ["Atrium", loading("vm")];
  if (!vm) return ["Atrium", gone("No such VM", `${site.name} has no such VM now. It may have been deleted there.`)];
  if (route.tab === "summary") look(site, vm);
  if (route.tab === "snapshots" || route.tab === "backups") lookShots(site, vm, route.tab);
  return [`${vm.name} – Atrium`, vmPage(site, vm, route, detail.key === named(site, vm) ? detail.settings : null, over())];
}

function draw() {
  if (!sites.length) return;
  // A VM that is gone is not picked any more.
  const there = new Set(sites.flatMap((site) => site.vms.map((vm) => named(site, vm))));
  for (const key of picked) if (!there.has(key)) picked.delete(key);
  $("new-vm").hidden = !sites.some((site) => may(site.role, "administrator"));
  $("add-server").hidden = $("keys").hidden = !may(me.role, "administrator");
  $("who").textContent = $("account-who").textContent = `${me.name} · ${roleName(me.role)}`;
  patch($("tree"), tree(sites, route, find, shut));
  const [title, inside] = page();
  document.title = title;
  patch($("main"), h("main", null, inside));
  read();
  drawTasks();
}

// The servers and VMs: beside the page for as long as it is wanted there, or over a small one until
// something is chosen. What is searched for is found in it, so it is there for that in any case.
const wide = matchMedia("(width >= 64rem)");
let sideShut = localStorage.getItem("side") === "shut";
let sideOver = false;
function side() {
  const shown = Boolean(find) || (wide.matches ? !sideShut : sideOver);
  $("side").toggleAttribute("data-open", shown);
  $("side-toggle").setAttribute("aria-expanded", String(shown));
  $("side-toggle").title = `${shown ? "Hide" : "Show"} the servers and VMs`;
}
$("side-toggle").onclick = () => {
  const show = !$("side").hasAttribute("data-open");
  if (wide.matches) {
    sideShut = !show;
    localStorage.setItem("side", show ? "open" : "shut");
  } else sideOver = show;
  if (!show && find) {
    $("find").value = find = "";
    draw();
  }
  side();
};
wide.onchange = side;
side();

// Settings that are not saved are asked about before their tab goes.
let leaving = false;
addEventListener("hashchange", async () => {
  const to = location.hash;
  if (to === hash) return;
  const mayLeave = $("main").querySelector(":scope > iframe")?.contentWindow?.mayLeave;
  const [from, next] = [route, routeOf(to)];
  const own = (r) => r.tab === "hardware" || r.tab === "options";
  const stays = own(from) && own(next) && from.site === next.site && from.vm === next.vm;
  if (mayLeave && !stays) {
    history.replaceState(null, "", hash || "#all/overview");
    if (leaving) return;
    leaving = true;
    const yes = await mayLeave();
    leaving = false;
    if (!yes) return;
    history.replaceState(null, "", to);
  }
  hash = to;
  route = routeOf(hash);
  sideOver = false;
  side();
  $("menu").hidePopover();
  draw();
});

$("find").oninput = () => {
  find = $("find").value.trim().toLowerCase();
  side();
  draw();
};
// Enter goes to the first that is found.
$("find").onkeydown = (event) => {
  if (event.key === "Enter" && find) [...$("tree").querySelectorAll("a")].find((a, i) => i && a.textContent.toLowerCase().includes(find))?.click();
};

$("theme").onclick = () => {
  const dark = document.documentElement.dataset.theme ? document.documentElement.dataset.theme === "dark" : matchMedia("(prefers-color-scheme: dark)").matches;
  localStorage.setItem("theme", dark ? "light" : "dark");
  theme();
};

const start = (site, vm) => canStart(vm) && site.act(vm.id, "start", vm.state === "suspended" ? "Resuming" : "Starting");
const suspend = (site, vm) => canSuspend(vm) && site.act(vm.id, "suspend", "Suspending");
const stop = (site, vm) => canStop(vm) && site.act(vm.id, "stop", "Shutting down", {});
async function force(site, vm) {
  const text = "It ends at once, as if its power were cut. What the guest has not saved is lost.";
  if (await ask(`Force ${vm.name} to stop?`, text, "Force Stop", { danger: true })) site.act(vm.id, "stop", "Stopping", { force: true });
}

// What can be done to a VM, under the button for that.
function openMenu(at) {
  const by = at.getBoundingClientRect();
  showMenu(...namedBy(at), (menu) => [by.right - menu.offsetWidth, by.bottom + 4 + menu.offsetHeight < innerHeight ? by.bottom + 4 : by.top - 4 - menu.offsetHeight]);
}

// Place it with its corner where `place` says, and on the page.
function showMenu(site, vm, place) {
  if (!vm?.id) return;
  // `not` is why it cannot be done now.
  const item = (label, does, classes = "", not = "") => {
    const one = h("button", { type: "button", class: `menu-item ${classes}`, disabled: Boolean(not) }, label, not && h("span", { class: "ml-auto pl-6 text-help" }, not));
    one.onclick = () => {
      $("menu").hidePopover();
      does();
    };
    return one;
  };
  const go = (tab) => () => (location.hash = pageOf(site, vm, tab));
  const idle = !site.busy.has(vm.id) && !site.offline;
  const first = [idle && canStart(vm) && item(vm.state === "suspended" ? "Resume" : "Start", () => start(site, vm)), idle && canStop(vm) && item("Stop", () => stop(site, vm)), idle && canSuspend(vm) && item("Suspend", () => suspend(site, vm))].filter(Boolean);
  const line = () => h("div", { class: "mx-3 my-1 border-t border-line" });
  const menu = $("menu");
  menu.replaceChildren(h("p", { class: "max-w-64 truncate px-3 py-1 text-help text-muted" }, vm.name), ...first, ...(first.length && !vm.problem ? [line()] : []), ...(vm.problem ? [] : [item("Console", go("console")), item("Screen", go("screen")), item("Hardware", go("hardware")), item("Options", go("options")), item("Snapshots", go("snapshots")), item("Backups", go("backups"))]), ...(vm.problem ? [] : !canMake(vm) ? [] : [line(), item(vm.template ? "New VM from This…" : "Clone…", () => openCloning(site, vm), "", !idle ? "Not now" : isUp(vm) ? "Stop it first" : canClone(vm) ? "" : "Resume and stop it first"), vm.template ? item("Make a VM Again", () => setTemplate(site, vm, false), "", idle ? "" : "Not now") : item("Make a Template…", () => setTemplate(site, vm, true), "", !idle ? "Not now" : isUp(vm) ? "Stop it first" : canClone(vm) ? "" : "Resume and stop it first"), item("Folder and Tags…", () => openSorting(site, vm), "", site.offline ? "Not now" : "")]), ...(idle && canForce(vm) ? [line(), item("Force Stop…", () => force(site, vm), "menu-danger")] : []));
  menu.showPopover();
  const [left, top] = place(menu);
  menu.style.left = `${Math.max(8, Math.min(left, innerWidth - 8 - menu.offsetWidth))}px`;
  menu.style.top = `${Math.max(8, Math.min(top, innerHeight - 8 - menu.offsetHeight))}px`;
  menu.querySelector("button:enabled")?.focus();
}
// The same with the right button, or the menu key, on a VM in the tree or a table.
$("center").addEventListener("contextmenu", (event) => {
  const at = event.target.closest("[data-menu]");
  if (!at) return;
  event.preventDefault();
  const [site, vm] = namedBy(at);
  const open = () => showMenu(site, vm, () => [event.clientX, event.clientY]);
  // Where the button is still down, as on a Mac, letting go of it would close the menu.
  if (event.buttons) addEventListener("pointerup", () => setTimeout(open), { once: true });
  else open();
});
// A menu stays where it was opened, and its button does not.
addEventListener("scroll", (event) => event.target !== $("menu") && $("menu").hidePopover(), { passive: true, capture: true });

const DO = {
  fold: (at) => (shut.delete(at.dataset.site) || shut.add(at.dataset.site), draw()),
  again: (at) => siteOf(at.dataset.site)?.refresh(),
  new: (at) => openMaking(siteOf(at.dataset.site)),
  remove: (at) => siteOf(at.dataset.site)?.remove(),
  menu: openMenu,
  start: (at) => start(...namedBy(at)),
  stop: (at) => stop(...namedBy(at)),
  "update-agent": (at) => {
    const [site, vm] = namedBy(at);
    site.act(vm.id, "agent", "Updating the agent");
  },
  "grow-in-guest": async (at) => {
    const [site, vm] = namedBy(at);
    const { mount } = at.dataset;
    const room = vm.guest?.disks.find((d) => d.mount === mount)?.room_mib;
    if (!room) return;
    const text = `Its partition and file system get the ${gb(room * 2 ** 20)} that are free right after them, while the VM runs. They cannot be made smaller again. A backup or snapshot from before lets you go back.`;
    if (await ask(`Grow ${mount} in ${vm.name}?`, text, "Grow")) site.act(vm.id, "guest-disk", "Growing the disk", { mount });
  },
  "install-agent": (at) => installAgent(...namedBy(at)),
  pick: (at) => (at.checked ? picked.add(at.dataset.vm) : picked.delete(at.dataset.vm), draw()),
  "pick-all": (at) => {
    for (const one of $("main").querySelectorAll('[data-do="pick"]:not(:disabled)')) at.checked ? picked.add(one.dataset.vm) : picked.delete(one.dataset.vm);
    draw();
  },
  only: (at) => (only.delete(at.dataset.tag) || only.add(at.dataset.tag), draw()),
  "make-from": (at) => openCloning(...namedBy(at)),
  "start-picked": () => forPicked(start),
  "stop-picked": () => forPicked(stop),
  "suspend-picked": () => forPicked(suspend),
  span: (at) => ((span = at.dataset.span), draw()),
  "as-table": (at) => (tables.delete(at.dataset.chart) || tables.add(at.dataset.chart), draw()),
  take: openTaking,
  "go-back": goBack,
  "drop-shot": dropShot,
  "forget-images": forgetImages,
  "upload-image": pickImage,
  "stop-upload": stopUpload,
  "drop-image": dropImage,
  "test-alert": testAlert,
  "stop-copying": (at) => call("POST", `/api/transfers/${at.dataset.task}/cancel`).catch(() => {}).then(lookTasks),
  older: () => lookLog(true),
  plan: openPlanning,
  "back-up": backUpNow,
  "end-backups": endBackups,
  "go-to-backup": goToBackup,
  "from-backup": openRenewing,
  "drop-backup": dropBackup,
  "new-key": () => openKeying(null),
  "change-key": (at) => openKeying(keys.list.find((key) => key.name === at.dataset.name)),
  "revoke-key": (at) => revoke(keys.list.find((key) => key.name === at.dataset.name)),
  tasks: () => {
    tasksOpen = !tasksOpen;
    localStorage.setItem("tasks", tasksOpen ? "open" : "shut");
    drawTasks();
  },
};
// Those picked that the page shows.
function forPicked(does) {
  for (const one of $("main").querySelectorAll('[data-do="pick"]:checked')) does(...namedBy(one));
}
$("center").addEventListener("click", (event) => {
  const at = event.target.closest("[data-do]");
  if (at) DO[at.dataset.do](at);
});

// Show this Mac and the servers added to it, if the browser is signed in.
async function begin() {
  try {
    me = await call("GET", "/api/me");
    const servers = await call("GET", "/api/servers");
    for (const site of sites) site.end();
    show(true);
    sites = [null, ...servers].map((server) => new Site(server));
    draw();
    lookTasks();
  } catch (e) {
    if (e instanceof SignedOut) return show(false);
    $("sign-in").hidden = false;
    $("sign-in-error").textContent = why(e);
  }
}

// The New VM dialog: the site to make it on.
let making = null;

// On the server given, else the one the page is about.
async function openMaking(site) {
  const on = sites.filter((s) => s.ready && !s.offline && may(s.role, "administrator"));
  making = site || siteOf(route.site) || on[0];
  if (!on.includes(making)) making = on[0];
  if (!making) return;
  $("making-form").reset();
  $("making-error").textContent = "";
  $("new-server").replaceChildren(...on.map((s) => new Option(s.name, s.id, false, s === making)));
  $("making").showModal();
  toStep(0);
  await offer();
}

const STEPS = ["Name and server", "CPU and memory", "Disk", "System", "Review"];
const cloudOf = () => $("new-installer").value.match(/^cloud:(.+)/)?.[1];
let step = 0;
function toStep(to) {
  step = to;
  const last = step === STEPS.length - 1;
  for (const at of document.querySelectorAll(".step")) at.hidden = Number(at.dataset.step) !== step;
  $("steps").replaceChildren(...STEPS.map((name, i) => h("li", { class: `flex items-center gap-2 text-help ${i === step ? "font-semibold" : "text-muted"}`, "aria-current": i === step && "step" },
    h("span", { class: `grid size-5 shrink-0 place-items-center rounded-full ring-1 ${i < step ? "bg-primary text-on-solid ring-primary" : i === step ? "text-ink ring-2 ring-primary" : "ring-border"}` }, i < step ? icon("check", "size-3") : String(i + 1)), h("span", { class: "max-sm:sr-only" }, name, i < step && h("span", { class: "sr-only" }, ", done")))));
  $("making-back").hidden = step === 0;
  $("making-go").textContent = last ? "Create" : "Next";
  $("making-error").textContent = "";
  if (last) {
    const installer = $("new-installer");
    const pairs = [["Name", $("new-name").value], ["Server", making.name], ["Virtual CPUs", $("new-cpus").value], ["Memory", `Up to ${sizeOf($("new-memory").value.trim())}`], ["Disk", sizeOf($("new-size").value.trim())], [cloudOf() ? "System" : "Installer", installer.value === "path" ? $("new-path").value : installer.selectedOptions[0].text],
      ...(cloudOf() ? [["User", $("new-user").value], ["Signs in with", [$("new-key").value.trim() && "SSH key", $("new-password").value && "Password, in the Console"].filter(Boolean).join("; ")], ["Packages", $("new-packages").value.trim() || "None"]] : [["Window", $("new-window").checked ? "On the Mac" : "None"]])];
    $("new-review").replaceChildren(...pairs.flatMap(([name, value]) => [h("dt", { class: "text-muted" }, name), h("dd", { class: "wrap-anywhere" }, value)]));
    $("making-go").focus();
  } else document.querySelector(`.step[data-step="${step}"] :is(input, select)`).focus();
}
$("making-back").onclick = () => toStep(step - 1);

// What the server chosen has for a new VM.
async function offer() {
  const site = making;
  $("making-go").disabled = true;
  try {
    const { mac, images, systems = [] } = await call("GET", `${site.base}/new`);
    if (site !== making) return;
    // Leave the Mac half of what it has.
    $("new-cpus").value = Math.max(1, Math.min(4, Math.floor(mac.cpus / 2)));
    $("new-memory").value = mac.memory && mac.memory < 8 * 2 ** 30 ? "2G" : "4G";
    $("new-size").value = "32G";
    $("new-hint-cpus").textContent = `of ${mac.cpus} on that Mac`;
    $("new-hint-memory").textContent = mac.memory ? `of ${gb(mac.memory)} on that Mac` : "";
    $("new-hint-size").textContent = mac.free === null ? "Takes room as it fills" : `Takes room as it fills; ${gb(mac.free)} free now`;
    const choices = images.map((name) => new Option(name, `image:${name}`));
    const group = (label, options) => h("optgroup", { label }, options);
    $("new-installer").replaceChildren(...(systems.length ? [group("A system that is ready to use", systems.map((s) => new Option(s.name, `cloud:${s.id}`)))] : []), group("An installer", [...choices, new Option("Another ISO on that Mac…", "path")]), new Option("Nothing yet", "none"));
    $("new-key").value = localStorage.getItem("ssh-key") || "";
    $("new-installer").onchange();
    $("making-error").textContent = "";
    $("making-go").disabled = false;
  } catch (e) {
    if (e instanceof SignedOut) return show(false);
    if (site === making) $("making-error").textContent = why(e);
  }
}
$("new-vm").onclick = () => openMaking(null);
$("new-server").onchange = () => {
  making = siteOf($("new-server").value);
  offer();
};

$("new-installer").onchange = () => {
  const other = $("new-installer").value === "path";
  for (const at of document.querySelectorAll(".new-path")) at.hidden = !other;
  $("new-path").required = other;
  const cloud = Boolean(cloudOf());
  for (const at of document.querySelectorAll(".new-cloud")) at.hidden = !cloud;
  document.querySelector(".new-window").hidden = cloud;
  $("new-user").required = cloud;
};
$("making-cancel").onclick = () => $("making").close();
$("making").addEventListener("close", () => ($("new-password").value = ""));

$("making-form").onsubmit = async (event) => {
  event.preventDefault();
  for (const at of document.querySelectorAll(`.step[data-step="${step}"] :is(input, select)`)) if (!at.reportValidity()) return;
  if (step === 3 && cloudOf() && !$("new-key").value.trim() && !$("new-password").value) {
    $("making-error").textContent = "Give an SSH key or a password, or nobody can sign in.";
    return $("new-key").focus();
  }
  if (step < STEPS.length - 1) return toStep(step + 1);
  const site = making;
  const from = $("new-installer").value;
  const cloud = cloudOf() && { image: cloudOf(), user: $("new-user").value, ssh_key: $("new-key").value.trim(), password: $("new-password").value, packages: $("new-packages").value };
  const installer = cloud ? { cloud } : from === "none" ? null : from === "path" ? { path: $("new-path").value.trim() } : { image: from.slice("image:".length) };
  const vm = { name: $("new-name").value, cpus: Number($("new-cpus").value), memory: $("new-memory").value, disk: $("new-size").value, window: $("new-window").checked, installer };
  $("making-error").textContent = "";
  $("making-go").disabled = true;
  try {
    const made = await call("POST", `${site.base}/new`, vm);
    if (cloud?.ssh_key) localStorage.setItem("ssh-key", cloud.ssh_key);
    $("making").close();
    await site.refresh();
    // One with a system takes a while, and Recent tasks tells how it goes.
    location.hash = made.making ? serverPage(site, "vms") : pageOf(site, made);
  } catch (e) {
    if (e instanceof SignedOut) return show(false);
    $("making-error").textContent = why(e);
  } finally {
    $("making-go").disabled = false;
  }
};

async function setTemplate(site, vm, on) {
  const text = "It is not started any more, so that it stays as it is, and VMs are made from it. Before, take out of it what each should have of its own, as SSH host keys and passwords. It can be made a VM again.";
  if (on && !(await ask(`Make ${vm.name} a template?`, text, "Make Template"))) return;
  site.act(vm.id, "template", on ? "Making a template" : "Making a VM", { on });
}

// The Folder and Tags dialog: the site and the VM it is about.
let sorted = null;
function openSorting(site, vm) {
  sorted = [site, vm];
  $("sorting-title").textContent = `Folder and tags of ${vm.name}`;
  $("sorting-error").textContent = "";
  $("sorting-folder").value = vm.folder || "";
  $("sorting-tags").value = (vm.tags || []).join(", ");
  $("sorting-folders").replaceChildren(...foldersOf(site.vms).map((folder) => new Option(folder)));
  const tags = tagsOf(sites.flatMap((s) => s.vms));
  $("sorting-hint").textContent = `Separated by commas.${tags.length ? ` There are: ${tags.join(", ")}.` : ""}`;
  $("sorting").showModal();
}
$("sorting-cancel").onclick = () => $("sorting").close();
$("sorting-form").onsubmit = async (event) => {
  event.preventDefault();
  const [site, vm] = sorted;
  $("sorting-error").textContent = "";
  $("sorting-go").disabled = true;
  try {
    await call("POST", site.path(vm.id, "labels"), { folder: $("sorting-folder").value, tags: $("sorting-tags").value.split(",") });
    await site.refresh();
    $("sorting").close();
  } catch (e) {
    if (e instanceof SignedOut) return show(false);
    $("sorting-error").textContent = e.message.endsWith(" 404.") ? `The Atrium of ${site.name} is too old for folders and tags. Update it there.` : why(e);
  } finally {
    $("sorting-go").disabled = false;
    lookTasks();
  }
};

// A name no VM there has, which begins so.
function freeName(site, begun) {
  const names = new Set(site.vms.map((one) => one.name.toLowerCase()));
  let name = begun;
  for (let n = 2; names.has(name.toLowerCase()); n++) name = `${begun}-${n}`;
  return name;
}

$("renewing-cancel").onclick = () => $("renewing").close();
$("renewing").addEventListener("close", () => (renewing = null));
$("renewing-form").onsubmit = async (event) => {
  event.preventDefault();
  const mine = renewing;
  const [site, vm, backup] = mine;
  $("renewing-error").textContent = "";
  $("renewing-go").disabled = true;
  setTimeout(lookTasks, 150);
  try {
    const made = await call("POST", site.path(vm.id, `backups/${backup.id}/vm`), { name: $("renewing-name").value });
    lookTasks();
    await site.refresh();
    if (renewing !== mine) return;
    $("renewing").close();
    // One that takes long is in Recent tasks until it is there.
    if (made.id) location.hash = pageOf(site, { id: made.id });
    else tasksOpen = true;
  } catch (e) {
    if (e instanceof SignedOut) return show(false);
    if (renewing === mine) $("renewing-error").textContent = e.message.endsWith(" 404.") ? `The Atrium of ${site.name} is too old for this. Update it there.` : why(e);
  } finally {
    if (renewing === mine) $("renewing-go").disabled = false;
  }
};

// The Clone dialog: the site and the VM it is about.
let cloned = null;

async function openCloning(site, vm) {
  const mine = (cloned = [site, vm]);
  $("cloning-form").reset();
  $("cloning-error").textContent = "";
  $("cloning-go").disabled = false;
  $("cloning-title").textContent = vm.template ? `New VM from ${vm.name}` : `Clone ${vm.name}`;
  $("cloning-go").textContent = vm.template ? "Make VM" : "Clone";
  $("clone-name").value = freeName(site, vm.template ? `${vm.name}-vm` : `${vm.name}-clone`);
  $("clone-server").replaceChildren(...[site, ...sites.filter((s) => s !== site)].map((s) => {
    const not = s === site ? "" : !s.ready || s.offline ? "offline" : may(s.role, "administrator") ? "" : "not an administrator there";
    const one = new Option(not ? `${s.name} (${not})` : s.name, s.id);
    one.disabled = Boolean(not);
    return one;
  }));
  $("clone-with-cdroms").hidden = true;
  drawCloning();
  $("cloning").showModal();
  $("clone-name").select();
  const settings = await call("GET", site.path(vm.id, "settings")).catch(() => null);
  if (cloned === mine) $("clone-with-cdroms").hidden = !settings?.cdroms.length;
}
// What is said of a clone depends on where it goes, and whether the VM stays.
function drawCloning() {
  const [site, vm] = cloned;
  const away = $("clone-server").value !== site.id;
  const moving = away && !vm.template && $("clone-move").checked;
  $("clone-to-move").hidden = !away || Boolean(vm.template);
  $("clone-note").textContent = moving ? "All its disks are copied there, and then the VM here goes to the Trash, with its snapshots. It keeps its network address. Its backups stay where they are."
    : away ? "All its disks are copied there, and it gets a network address of its own. Snapshots and passkeys stay with the original."
      : "The clone has a copy of every disk the VM writes to, and a network address of its own. Passkeys stay with the original.";
  $("clone-away").hidden = !away;
  $("clone-same").hidden = moving;
  $("clone-hint-cdroms").textContent = away ? "Their files are copied too." : "You are asked to agree to them when the clone first starts.";
  $("cloning-go").textContent = moving ? "Move" : vm.template ? "Make VM" : away ? "Copy" : "Clone";
}
$("clone-server").onchange = $("clone-move").onchange = drawCloning;
$("cloning-cancel").onclick = () => $("cloning").close();
$("cloning").addEventListener("close", () => (cloned = null));

$("cloning-form").onsubmit = async (event) => {
  event.preventDefault();
  const mine = cloned;
  const [site, vm] = mine;
  $("cloning-error").textContent = "";
  $("cloning-go").disabled = true;
  setTimeout(lookTasks, 150);
  const [name, cdroms, to] = [$("clone-name").value, $("clone-cdroms").checked, $("clone-server").value];
  try {
    if (to !== site.id) {
      const known = (id) => siteOf(id).server?.id ?? null;
      await call("POST", "/api/transfers", { from: known(site.id), vm: vm.id, to: known(to), name, cdroms, move: !vm.template && $("clone-move").checked });
      // How it goes is said there, for as long as it takes.
      tasksOpen = true;
      lookTasks();
      if (cloned === mine) $("cloning").close();
      return;
    }
    const made = await call("POST", site.path(vm.id, "clone"), { name, cdroms });
    lookTasks();
    await site.refresh();
    if (cloned !== mine) return;
    $("cloning").close();
    // One that takes long is in Recent tasks until it is there.
    if (made.id) location.hash = pageOf(site, { id: made.id });
  } catch (e) {
    if (e instanceof SignedOut) return show(false);
    if (cloned === mine) $("cloning-error").textContent = why(e);
  } finally {
    if (cloned === mine) $("cloning-go").disabled = false;
  }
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
      location.hash = serverPage(sites.at(-1));
    }
  } catch (e) {
    if (e instanceof SignedOut) return show(false);
    $("adding-error").textContent = why(e);
  } finally {
    $("adding-go").disabled = false;
  }
};

$("planning-cancel").onclick = () => $("planning").close();
$("planning-form").onsubmit = async (event) => {
  event.preventDefault();
  const [site, vm] = planning;
  const day = $("planning-every").value;
  const [hour, minute] = $("planning-at").value.split(":").map(Number);
  const plan = { ...(day !== "" && { weekday: Number(day) }), hour, minute, keep: Number($("planning-keep").value), folder: $("planning-folder").value.trim(), shut_down: true };
  const text = `${SHUTDOWN(vm.name)}\n\nThis is done by itself, ${everyOf(plan)}, until you turn it off. Nobody is asked then.`;
  if (!(await ask(`Let Atrium shut down ${vm.name} for backups?`, text, "Agree and Schedule"))) return;
  $("planning-error").textContent = "";
  $("planning-go").disabled = true;
  const done = await aboutShots(site, vm, "backups/schedule", "Scheduling backups", plan);
  $("planning-go").disabled = false;
  if (done) return $("planning").close();
  // The dialog is over what would say it.
  $("planning-error").textContent = shots.error;
  shots.error = "";
};
$("taking-cancel").onclick = () => $("taking").close();
$("taking-form").onsubmit = (event) => {
  event.preventDefault();
  $("taking").close();
  aboutShots(...taking, "snapshots", "Taking a snapshot", { name: $("taking-name").value });
};

// The dialog for a new key, or with one for its role. A new one is shown in it, once.
let keying = null;
function openKeying(key) {
  keying = key;
  $("keying-form").reset();
  $("keying-form").hidden = false;
  $("keying-made").hidden = true;
  $("keying-error").textContent = "";
  $("keying-title").textContent = key ? `Role of ${key.name}` : "New key";
  $("keying-named").hidden = Boolean(key);
  $("keying-name").required = !key;
  $("keying-go").textContent = key ? "Change" : "Create";
  $("keying-role").value = key ? key.role : "viewer";
  $("keying-role").onchange();
  $("keying-note").textContent = key ? `Browsers signed in with it have to sign in again${key.yours ? ", this one too" : ""}.` : "";
  $("keying").showModal();
}
$("keying-role").replaceChildren(...ROLES.map((role, i) => new Option(ABOUT_ROLES[i][0], role)));
$("keying-role").onchange = () => ($("keying-about").textContent = ABOUT_ROLES[ROLES.indexOf($("keying-role").value)][1]);
$("keying-cancel").onclick = $("keying-done").onclick = () => $("keying").close();
$("keying").addEventListener("close", () => ($("keying-secret").textContent = $("keying-copied").textContent = ""));
$("keying-form").onsubmit = async (event) => {
  event.preventDefault();
  $("keying-error").textContent = "";
  $("keying-go").disabled = true;
  const role = $("keying-role").value;
  try {
    if (keying) {
      await call("POST", "/api/keys/role", { name: keying.name, role });
      $("keying").close();
    } else {
      const { key } = await call("POST", "/api/keys", { name: $("keying-name").value, role });
      $("keying-title").textContent = "Your new key";
      $("keying-secret").textContent = key;
      $("keying-form").hidden = true;
      $("keying-made").hidden = false;
      $("keying-done").focus();
    }
    lookKeys(true);
    lookTasks();
  } catch (e) {
    if (e instanceof SignedOut) return show(false);
    $("keying-error").textContent = why(e);
  } finally {
    $("keying-go").disabled = false;
  }
};

async function revoke(key) {
  const text = `Nothing can sign in with it any more, and browsers that did are signed out${key.yours ? ", this one too" : ""}. This cannot be undone.`;
  if (!(await ask(`Revoke ${key.name}?`, text, "Revoke", { danger: true }))) return;
  try {
    await call("POST", "/api/keys/revoke", { name: key.name });
  } catch (e) {
    if (e instanceof SignedOut) return show(false);
    keys.error = why(e);
    return draw();
  }
  lookKeys(true);
  lookTasks();
}

async function copy(from, said) {
  try {
    await navigator.clipboard.writeText($(from).textContent);
    $(said).textContent = "Copied.";
  } catch {
    $(said).textContent = "The browser did not allow copying: select the text instead.";
  }
}
// An agent gets into a guest over SSH, whose passwords are for a terminal to ask for.
async function installAgent(site, vm) {
  $("agent-title").textContent = `Install the agent in ${vm.name}`;
  $("agent-where").textContent = `Run this in Terminal on ${site.name}, with the name of a user of the guest who may use sudo in place of USER:`;
  $("agent-copied").textContent = "";
  $("agent-command").textContent = "…";
  $("agent").showModal();
  try {
    $("agent-command").textContent = (await call("GET", site.path(vm.id, "agent"))).command;
  } catch (e) {
    if (e instanceof SignedOut) return show(false);
    $("agent-command").textContent = why(e);
  }
}
$("agent-copy").onclick = () => copy("agent-command", "agent-copied");
$("agent-done").onclick = () => $("agent").close();

$("copy-command").onclick = () => copy("key-command", "copied");
$("keying-copy").onclick = () => copy("keying-secret", "keying-copied");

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

// Under its button, and gone once something in it is chosen.
$("account-menu").ontoggle = (event) => {
  if (event.newState !== "open") return;
  const menu = $("account-menu");
  const by = $("account").getBoundingClientRect();
  menu.style.left = `${Math.max(8, by.right - menu.offsetWidth)}px`;
  menu.style.top = `${by.bottom + 4}px`;
  menu.querySelector(".menu-item:not([hidden])").focus();
};
$("keys").onclick = () => $("account-menu").hidePopover();

$("sign-out").onclick = async () => {
  $("account-menu").hidePopover();
  await call("DELETE", "/api/session").catch(() => {});
  show(false);
};

begin();
