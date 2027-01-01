// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
"use strict";

const REFRESH_MS = 2000;
// For another server that does not answer.
const RETRY_MS = 10000;

let sites = [];

function show(signedIn) {
  $("center").hidden = !signedIn;
  $("sign-in").hidden = signedIn;
  if (signedIn) return;
  for (const dialog of document.querySelectorAll("dialog[open]")) dialog.close();
  for (const site of sites) site.end();
  sites = [];
  $("key").focus();
}

const sizeOf = (memory) => memory.replace(/G(iB|B)?$/, " GB").replace(/M(iB|B)?$/, " MB").replace(/^\d+$/, "$& MB");

// Two copies of one bundle share an id, and one that cannot be read has none.
const keyOf = (vm) => `${vm.id}/${vm.name}`;

// One Mac's VMs: this server's own, or those of another it passes requests on to.
class Site {
  constructor(server) {
    this.server = server;
    this.base = vmsOf(server?.id);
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
    for (const at of this.element.querySelectorAll(".new-vm")) at.onclick = () => openMaking(this);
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
      const none = this.vms.length === 0;
      this.part(".loading").hidden = true;
      this.part(".empty").hidden = !none;
      this.part(".list").hidden = none;
      this.part(".new-vm").hidden = none;
      delete this.element.dataset.stale;
      this.draw();
    } catch (e) {
      if (mine !== this.asking) return;
      if (e instanceof SignedOut) return show(false);
      this.part(".offline").textContent = `Not up to date. ${why(e)}`;
      this.part(".offline").hidden = false;
      this.part(".loading").hidden = true;
      this.element.dataset.stale = "";
      if (this.server) pause = RETRY_MS;
    }
    this.timer = setTimeout(() => this.refresh(), pause);
  }

  // What each column says, by its class in the row.
  facts(vm) {
    const busy = this.busy.get(vm.id);
    const state = vm.problem ? "error" : vm.state;
    const [word, more] = busy ? [busy] : STATES[state];
    const facts = { ".word": word, ".state-more": more, ".cpus": "", ".cpus-more": "", ".memory": "", ".memory-more": "", ".network": "" };
    if (!vm.problem) {
      facts[".cpus"] = `${vm.cpus} ${vm.cpus === 1 ? "CPU" : "CPUs"}`;
      facts[".memory"] = sizeOf(vm.memory);
      facts[".network"] = vm.ssh_port ? `SSH port ${vm.ssh_port}` : vm.address || "";
    }
    if (vm.usage) {
      facts[".cpus-more"] = `${(vm.usage.cpu_permille / 10).toFixed(0)}% of the Mac`;
      facts[".memory-more"] = `${gb(vm.usage.held_mib * 2 ** 20)} in use`;
    }
    return [busy ? "busy" : state, facts];
  }

  makeRow(key) {
    const row = $("row").content.firstElementChild.cloneNode(true);
    const vm = () => this.vms.find((v) => keyOf(v) === key);
    const part = (name) => row.querySelector(name);
    const menu = part(".menu");
    part(".more").popoverTargetElement = menu;
    menu.addEventListener("beforetoggle", (event) => {
      if (event.newState !== "open") return;
      // Under its button, or over it where there is no room below.
      const at = part(".more").getBoundingClientRect();
      const below = at.bottom + 160 < innerHeight;
      Object.assign(menu.style, {
        left: "auto",
        right: `${document.documentElement.clientWidth - at.right}px`,
        top: below ? `${at.bottom + 4}px` : "auto",
        bottom: below ? "auto" : `${innerHeight - at.top + 4}px`,
      });
    });
    for (const item of menu.querySelectorAll(".menu-item")) item.addEventListener("click", () => menu.hidePopover());
    part(".start").onclick = () => this.act(vm().id, "start", "Starting");
    part(".stop").onclick = () => this.act(vm().id, "stop", "Shutting down", {});
    part(".force").onclick = async () => {
      const { id, name } = vm();
      const text = "It ends at once, as if its power were cut. What the guest has not saved is lost.";
      if (await ask(`Force ${name} to stop?`, text, "Force Stop", { danger: true })) this.act(id, "stop", "Stopping", { force: true });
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
      const [state, facts] = this.facts(vm);
      row.querySelector(".state").dataset.state = state;
      set(".name", vm.name);
      for (const [name, text] of Object.entries(facts)) set(name, text || "");
      set(".error", this.failed.get(vm.id) || vm.problem || "");
      const atRest = vm.state === "stopped" || vm.state === "suspended";
      const show = (name, shown) => {
        const at = row.querySelector(name);
        at.hidden = !shown || !vm.id;
        at.disabled = this.busy.has(vm.id);
        return at;
      };
      const which = new URLSearchParams({ vm: vm.id, ...(this.server && { server: this.server.id }) });
      // A VM that is up shows what there is to see of it; the other way in is in the menu.
      const view = vm.screen ? "screen" : "console";
      show(".open-view", !atRest).href = `/${view}?${which}`;
      set(".open-view", vm.screen ? "Screen" : "Console");
      show(".open-settings", true).href = `/settings?${which}`;
      show(".menu-screen", atRest).href = `/screen?${which}`;
      show(".menu-console", atRest || view !== "console").href = `/console?${which}`;
      show(".start", atRest).textContent = vm.state === "suspended" ? "Resume" : "Start";
      show(".stop", vm.state === "running" || vm.state === "paused-disk-full");
      const force = !atRest && vm.state !== "parked";
      show(".force", force);
      show(".force-apart", force && view !== "console");
      const more = show(".more", atRest || force || view !== "console");
      more.disabled = false;
      more.setAttribute("aria-label", `More for ${vm.name}`);
    });
    for (const key of gone) {
      this.rows.get(key).remove();
      this.rows.delete(key);
    }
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
    if (!(await ask(`Remove ${this.server.name}?`, text, "Remove", { danger: true }))) return;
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

// A menu stays where it was opened, and its row does not.
addEventListener("scroll", () => document.querySelector(".menu:popover-open")?.hidePopover(), { passive: true });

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
  $("new-hint-cpus").textContent = `of ${mac.cpus} on that Mac`;
  $("new-hint-memory").textContent = mac.memory ? `of ${gb(mac.memory)} on that Mac` : "";
  $("new-hint-size").textContent = mac.free === null ? "Takes room as it fills" : `Takes room as it fills; ${gb(mac.free)} free now`;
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

$("copy-command").onclick = async () => {
  try {
    await navigator.clipboard.writeText($("key-command").textContent);
    $("copied").textContent = "Copied.";
  } catch {
    $("copied").textContent = "The browser did not allow copying: select the command instead.";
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
