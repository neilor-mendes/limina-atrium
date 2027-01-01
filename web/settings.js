// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// A VM's settings, as limina's own Settings window has them: nothing is written until Save.
"use strict";

const REFRESH_MS = 2000;
const GB = 2 ** 30;
const vm = here();

// As the server last told them, and the same in the form's own values.
let shown = null;
let base = {};
// What the form holds, by setting.
let form = {};
// The drives, in the order the VM tries them: {drive, info} with what is asked of the server, and
// what it said of one the VM has. `gone` is one that Save detaches.
let drives = [];
let resetTpm = false;
let saving = false;
let state = null;

const capital = (text) => text[0].toUpperCase() + text.slice(1);
const choices = (...pairs) => pairs.map(([value, title, tip]) => ({ value, title, tip }));
const COLOURS = ["blue", "orange", "green", "purple", "pink", "teal", "indigo", "yellow", "brown", "mint", "cyan"];

const memoryBytes = (text) => {
  const [, number, unit] = /^\s*(\d+)\s*([gm]?)(?:ib|b)?\s*$/i.exec(text) || [];
  return number ? number * (unit.toLowerCase() === "g" ? GB : 2 ** 20) : null;
};

// Every setting, by section. `outside` is one a suspended VM lets change, `off` says why another
// cannot be used, and `warn` what to think of before saving what is typed.
const SECTIONS = [
  {
    id: "general", title: "General", icon: "general", about: "What this VM is called.",
    rows: [
      { key: "name", label: "Name", kind: "text", outside: true, help: "Shown here, in Limina's control center and in the VM's window.", setup: (at) => ((at.maxLength = 100), (at.placeholder = shown.folder)) },
      { key: "colour", label: "Colour", kind: "choice", outside: true, options: () => [...choices(["", "Automatic"]), ...COLOURS.map((c) => ({ value: c, title: capital(c) }))], help: "Its colour in Limina's control center. Automatic gives it one no other machine has." },
      { label: "Location", kind: "fixed", text: () => shown.location },
    ],
  },
  {
    id: "processors", title: "Processors & Memory", icon: "cpu", about: "How much of the Mac the VM may use, and how readily it gives it back.",
    rows: [
      { key: "cpus", label: "Virtual CPUs", kind: "number", min: 1, max: 255, note: () => `of ${shown.mac.cpus} on the Mac`, help: "How many CPUs the guest sees.", warn: (v) => v > shown.mac.cpus && `More than the Mac's ${shown.mac.cpus}. It works, and is only slower.` },
      { key: "cpu_reclaim", label: "CPU reclaim", kind: "choice", outside: true, help: "Hands idle virtual CPUs back to the Mac.", options: () => choices(["disabled", "Off", "all virtual CPUs are always available."], ["light", "Light", "keeps at least half of them online."], ["moderate", "Moderate", "goes down to two."], ["aggressive", "Aggressive", "goes down to a single one."]) },
      { key: "memory", label: "Memory", kind: "short", note: () => (shown.mac.memory ? `of ${gb(shown.mac.memory)} on the Mac` : ""), help: "The most RAM the guest can have, such as 8G or 512M. It starts smaller and grows as Linux needs it.", warn: (v) => memoryBytes(v) !== null && memoryBytes(v) < 256 * 2 ** 20 ? `That is ${gb(memoryBytes(v))}, too little to start. For gigabytes add a G, as in 4G.` : shown.mac.memory && memoryBytes(v) >= shown.mac.memory && "As much as the whole Mac has, or more. The Mac and the VM both slow down when the guest fills it." },
      { key: "reclaim", label: "Reclaim", kind: "choice", outside: true, help: "How readily idle guest memory goes back to the Mac.", options: () => choices(["disabled", "Disabled", "only memory the guest frees goes back."], ["light", "Light", "takes memory back only when the Mac runs short."], ["moderate", "Moderate", "leaves the guest a disk cache of an eighth of its memory, and less as the Mac runs short."], ["aggressive", "Aggressive", "takes back everything the guest is not using whenever it is idle."]) },
      { key: "ipa_granule", label: "Memory pages", kind: "choice", help: "Must suit the page size of the guest's kernel.", options: () => choices(["4k", "4 KB", "suits any guest."], ["16k", "16 KB", "only for a guest kernel with 16 KB pages. It runs a few percent faster."]) },
    ],
  },
  {
    id: "display", title: "Display", icon: "display", about: "Where the guest's screen is shown, and how it follows the window.",
    rows: [
      { key: "window", label: "Window", kind: "check", text: "Open a window on the Mac", help: "When the VM starts. Without one it runs in the background." },
      { key: "screen", label: "Screen", kind: "check", text: "Give it a screen all the same", show: () => !form.window, help: "To see and use from here. Without one the VM is reached by its console or SSH. Needs a Limina that knows this setting." },
      { key: "serial_console", label: "Serial console", kind: "choice", help: "Where Linux prints, and offers a login. The serial line is what Console shows here.", options: () => choices(["off", "Display only"], ["both", "Display and serial"], ["only", "Serial only"]) },
      { key: "display_mode", label: "Resolution", kind: "choice", help: "How the guest's resolution follows the window.", options: () => choices(["host", "Match Host", "the resolution of the screen the window is on; full screen fits exactly."], ["dynamic", "Dynamic", "follows the window as it is resized."], ["fixed", "Fixed Size", "one resolution, set at boot, that never changes."]) },
      { key: "fixed_size", label: "Fixed size", kind: "choice", off: () => form.display_mode !== "fixed" && "Used with Fixed Size.", help: "The guest's resolution.", options: () => [...new Set([...(shown.resolution.includes("x") ? [shown.resolution] : []), ...shown.mac.resolutions])].map((r) => ({ value: r, title: r.replace("x", " × ") })) },
      { key: "notch", label: "Notch", kind: "choice", help: "Full screen on a MacBook's built-in display.", options: () => choices(["avoid", "Avoid", "keeps the guest below the camera housing."], ["extend", "Use Full Screen", "gives the guest the whole panel; the housing covers part of its top edge."]) },
      { key: "edge_hold", label: "Edge hold", kind: "choice", help: "How firmly the pointer stays in a full-screen guest. Limina needs the Accessibility permission for it.", options: () => choices(["off", "Off", "the pointer is free, as in a window."], ["light", "Light", "hold for 0.15 s at the top edge."], ["standard", "Standard", "hold for 0.30 s at the top edge."], ["firm", "Firm", "hold for 0.60 s at the top edge."]) },
      { key: "metal_transport", label: "GPU", kind: "check", text: "Metal transport", off: () => !shown.metal_possible && "Not available: this VM's GPU is software 2D only.", help: "Experimental: Limina's own GPU transport to Metal. Only a guest with Limina's GPU drivers uses it." },
    ],
  },
  {
    id: "network", title: "Network", icon: "network", about: "How the guest reaches the network, and how you reach it.",
    rows: [
      { key: "network", label: "Network", kind: "choice", help: "How the guest reaches the network.", options: networkChoices },
      { key: "ssh_port", label: "SSH port", kind: "number", min: 0, max: 65535, outside: true, off: () => form.network !== "nat" && "Used with NAT.", note: () => "0 = automatic", help: "The port on the Mac forwarded to the guest's SSH, with NAT." },
    ],
  },
  { id: "disks", title: "Disks", icon: "disk", about: "The VM's disks and CD-ROM drives, in the order it tries them at start.", rows: [] },
  {
    id: "security", title: "Security", icon: "shield", about: "The VM's virtual TPM.",
    rows: [{ key: "tpm", label: "TPM 2.0", kind: "check", text: "Enabled", help: "A virtual TPM the guest can seal secrets to, like disk-encryption keys.", extra: resetButton }],
  },
  {
    id: "advanced", title: "Advanced", icon: "sliders", about: "How the hardware is described to the guest.",
    rows: [
      { key: "machine", label: "Machine", kind: "choice", help: "How the hardware is described to the guest.", options: () => choices(["acpi", "ACPI", "what PCs and Arm servers use. A stock guest gets its power and sleep buttons, the TPM and the battery through it."], ["device-tree", "Device tree", "the older Arm description."]) },
      { key: "nested_virt", label: "Nested VMs", kind: "check", text: "Allow VMs inside this VM", off: () => !shown.mac.nested && "Not available: needs a Mac with an M3 or later.", help: "Lets the guest run virtual machines of its own. Everything in it runs slower, even when none does." },
      { key: "snd_short_steps", label: "Sound", kind: "check", text: "Keep in step with video", off: () => !shown.snd && "Not available: this VM has no sound device.", help: "Sets up shorter sound steps in the guest at each start. For one without Limina's tools." },
    ],
  },
];
const ROWS = SECTIONS.flatMap((s) => s.rows).filter((r) => r.key);

function networkChoices() {
  const nets = choices(["none", "None", "no network device."], ["nat", "NAT", "shares the Mac's connection. You reach the guest through the SSH port."]);
  const tip = "joins this interface's network with an address from its router, like another machine there. Goes around the Mac's VPN.";
  for (const u of shown.mac.uplinks) nets.push({ value: `bridged:${u.name}`, title: `Bridged: ${u.label}`, tip });
  // The one it is on now, though the Mac does not offer it at the moment.
  if (!nets.some((n) => n.value === base.network)) {
    const name = base.network.slice("bridged:".length);
    nets.push({ value: base.network, title: name ? `Bridged: ${name} (not available now)` : "Bridged: no interface chosen", tip: "the VM cannot start until an interface is chosen." });
  }
  return nets;
}

// The server's settings as the form has them.
function valuesOf(s) {
  const fixed = s.resolution.includes("x");
  const values = { name: s.name || "", colour: s.colour || "", display_mode: fixed ? "fixed" : s.resolution, fixed_size: fixed ? s.resolution : s.mac.resolutions[0] };
  values.network = s.network.mode === "bridged" ? `bridged:${s.network.uplink || ""}` : s.network.mode;
  for (const { key } of ROWS) values[key] ??= s[key];
  return values;
}

// What Save asks for: only what is not as it was.
function changes() {
  const what = {};
  for (const { key } of ROWS) if (form[key] !== base[key]) what[key] = form[key];
  delete what.display_mode;
  delete what.fixed_size;
  const size = form.display_mode === "fixed" ? form.fixed_size : form.display_mode;
  if (size !== shown.resolution) what.resolution = size;
  if (what.network) {
    const [mode, uplink] = what.network.split(":");
    what.network = mode === "bridged" ? { mode, uplink } : { mode };
  }
  // Kept with the VM, and used when it has NAT again.
  if (form.network !== "nat") delete what.ssh_port;
  if (resetTpm) what.reset_tpm = true;
  const wanted = drives.filter((d) => !d.gone).map((d) => d.drive);
  if (JSON.stringify(wanted) !== JSON.stringify(shown.order)) what.drives = wanted;
  return what;
}

const isDirty = () => shown !== null && Object.keys(changes()).length > 0;

// Take what the server says as what there is, and drop what was typed.
function take(answer) {
  shown = answer;
  base = valuesOf(answer);
  form = { ...base };
  resetTpm = false;
  drives = answer.order.map((place) => ({ drive: { ...place }, info: answer[`${place.kind}s`][place.index] }));
  $("name").textContent = answer.name || answer.folder;
  document.title = `${$("name").textContent} settings – Atrium`;
  build();
  update();
}

const inputs = new Map();

function build() {
  inputs.clear();
  $("sections").replaceChildren(...SECTIONS.map((section) => {
    const link = element("a", "menu-item gap-2 aria-[current]:bg-selected aria-[current]:font-medium", section.title);
    link.href = `#${section.id}`;
    link.prepend(icon(section.icon));
    return link;
  }));
  $("form").replaceChildren(...SECTIONS.map((section) => {
    const at = element("section");
    at.id = `section-${section.id}`;
    const head = element("div", "mb-4 flex items-start justify-between gap-4");
    const words = element("div");
    words.append(element("h2", "text-heading", section.title), element("p", "text-muted", section.about));
    head.append(words);
    at.append(head);
    if (section.id === "disks") {
      const add = element("button", "btn", "Add…");
      add.type = "button";
      add.id = "add";
      add.popoverTargetElement = $("add-menu");
      head.append(add);
      const list = element("ul", "card divide-y divide-line");
      list.id = "drives";
      at.append(list, element("p", "hint mt-3", "Save makes, grows, attaches and detaches them. If an image is outside the VM's own folder, Limina asks you on the Mac before the VM next starts."));
      return at;
    }
    const rows = element("div", "card divide-y divide-line px-4");
    rows.append(...section.rows.map(settingRow));
    at.append(rows);
    if (section.id === "general") at.append(deletion());
    return at;
  }));
  visit();
}

function settingRow(row) {
  const at = element("div", "setting");
  const label = element(row.kind === "check" || row.kind === "fixed" ? "p" : "label", "label", row.label);
  const side = element("div", "min-w-0");
  const control = element("div", "control");
  side.append(control);
  at.append(label, side);
  if (row.kind === "fixed") {
    control.append(element("span", "text-help text-muted wrap-anywhere", row.text()));
    return at;
  }
  const id = `set-${row.key}`;
  const input = document.createElement(row.kind === "choice" ? "select" : "input");
  input.id = id;
  if (row.kind === "check") {
    input.type = "checkbox";
    input.className = "check";
    const text = element("label", "flex items-center gap-2");
    text.append(input, row.text);
    control.append(text);
  } else {
    label.htmlFor = id;
    input.className = row.kind === "number" || row.kind === "short" ? "field max-w-28" : row.kind === "text" ? "field max-w-sm" : "field";
    if (row.kind === "choice") input.replaceChildren(...row.options().map((o) => new Option(o.title, o.value)));
    else Object.assign(input, { required: row.kind !== "text", autocomplete: "off" });
    if (row.kind === "number") Object.assign(input, { type: "number", min: row.min, max: row.max });
    control.append(input);
  }
  if (row.kind === "check") input.checked = form[row.key];
  else input.value = form[row.key];
  row.setup?.(input);
  const notes = { input, at };
  if (row.key === "colour") control.append((notes.swatch = element("span")));
  if (row.note) control.append(element("span", "hint", row.note()));
  if (row.extra) control.append(...row.extra());
  for (const name of ["help", "tip", "warning", "lock"]) side.append((notes[name] = element("p", name === "warning" ? "pending" : "hint empty:hidden")));
  notes.help.id = `${id}-help`;
  input.setAttribute("aria-describedby", notes.help.id);
  input.addEventListener("input", () => {
    form[row.key] = row.kind === "check" ? input.checked : row.kind === "number" ? (input.value === "" ? null : Number(input.value)) : input.value;
    update();
  });
  inputs.set(row, notes);
  return at;
}

function resetButton() {
  const at = element("button", "btn btn-danger", "Reset TPM…");
  at.type = "button";
  at.id = "reset-tpm";
  at.onclick = async () => {
    const text = "When you save, the TPM is removed, and the next start makes a new one. Every secret sealed to it, such as a disk-encryption key, becomes unrecoverable.";
    if (!(await ask("Reset the TPM?", text, "Reset on Save", { danger: true }))) return;
    resetTpm = true;
    update();
  };
  return [at];
}

function deletion() {
  const at = element("div", "card mt-6 flex flex-wrap items-center justify-between gap-4 p-4");
  const words = element("div", "min-w-0 flex-1");
  words.append(element("h3", "text-section", "Delete this VM"), element("p", "hint", "It goes to the Trash on the Mac with the disks in its folder, and can be put back from there."));
  const button = element("button", "btn btn-danger", "Move to Trash…");
  button.type = "button";
  button.id = "delete";
  button.onclick = async () => {
    const text = "It goes to the Trash on its Mac with the disks in its folder; images elsewhere stay where they are. The space is free again once the Trash is emptied there.";
    if (!(await ask(`Delete ${$("name").textContent}?`, text, "Move to Trash", { danger: true }))) return;
    try {
      await call("POST", vm.path("delete"));
      shown = null;
      top.location.href = "/";
    } catch (e) {
      fail(e);
    }
  };
  at.append(words, button);
  return at;
}

// Decide everything that follows from the form and the VM's state.
function update() {
  const open = shown.open;
  for (const [row, { input, at, swatch, help, tip, warning, lock }] of inputs) {
    at.hidden = row.show ? !row.show() : false;
    const off = row.off?.();
    input.disabled = saving || off !== undefined && off !== false || open === "nothing" || (open === "outside" && !row.outside);
    help.textContent = off || row.help || "";
    const option = row.kind === "choice" && !off && row.options().find((o) => o.value === form[row.key]);
    tip.textContent = option?.tip ? `${option.title}: ${option.tip}` : "";
    warning.textContent = (!off && form[row.key] !== null && row.warn?.(form[row.key])) || "";
    lock.textContent = open === "outside" && !row.outside ? "Locked while the VM is suspended." : "";
    if (swatch) swatch.className = form.colour ? `size-4 rounded-full bg-vm-${form.colour}` : "";
  }
  const all = open === "all" && !saving;
  $("reset-tpm").disabled = !all || resetTpm || !shown.tpm_state;
  $("reset-tpm").textContent = resetTpm ? "Will Reset on Save" : "Reset TPM…";
  $("reset-tpm").title = shown.tpm_state ? "" : "Nothing to reset yet: the TPM is made the first time the VM starts with it on.";
  $("delete").disabled = !all;
  $("add").hidden = open !== "all";
  $("add").disabled = saving;
  drawDrives(all);

  const dirty = isDirty();
  const name = $("name").textContent;
  $("note").hidden = open === "all";
  $("note").textContent = open === "outside"
    ? "This VM is suspended, and goes on with what it was saved with. Resume it and shut it down to change the settings that are locked."
    : `${name} is ${state === "stopping" ? "shutting down" : "running"}. ${dirty ? "Your changes are kept: shut it down to save them." : "Shut it down to change its settings."}`;
  const growing = drives.some((d) => !d.gone && d.drive.size && d.drive.kind === "disk");
  const first = resetTpm && growing ? "The TPM is reset and the disks grown when you save. " : resetTpm ? "The TPM is reset when you save. " : growing ? "The disks are grown when you save. " : "";
  $("status").textContent = `${first}Changes apply the next time the VM starts.`;
  $("unsaved").textContent = dirty ? "Not saved yet." : "";
  $("save").disabled = !dirty || saving || open === "nothing";
  $("save").textContent = saving ? "Saving…" : "Save";
  $("revert").disabled = !dirty || saving;
}

// ---- Disks

const fileOf = (path) => path.split("/").pop();
const stemOf = (path) => fileOf(path).replace(/\.[^.]+$/, "");
const folderOf = (path) => path.split("/").at(-2) || "the Mac";
const whereIs = (path) => (!path.startsWith("/") || path.startsWith(`${shown.location}/`) ? "In this machine" : `Linked from ${folderOf(path)}`);

// What a drive's row says: its picture, name, a note in a tone, a line under it, and its buttons.
function describe(d, i) {
  const { kind, size, path } = d.drive;
  const act = (title, does, label) => ({ title, does, label });
  const remove = () => drives.splice(i, 1);
  if (kind === "new-disk") return { icon: "disk", name: "New disk", note: "Made when you save", tone: "text-warning", detail: `${size.replace("G", " GB")} · In this machine`, acts: [act("Remove", remove)] };
  if (kind === "attach-disk") return { icon: "disk", name: stemOf(path), path, note: "Attached when you save", tone: "text-warning", detail: whereIs(path), acts: [act("Remove", remove)] };
  const change = act("Change…", () => enterPath("cd", `Change ${fileOf(path || d.info.path)}`, "Change", (to) => (drives[i] = { drive: { kind: "attach-cdrom", path: to } })));
  if (kind === "attach-cdrom") return { icon: "cd", name: fileOf(path), path, note: "Attached when you save", tone: "text-warning", detail: `CD · ${folderOf(path)}`, acts: [change, act("Eject", remove)] };
  if (kind === "cdrom") {
    const cd = { icon: "cd", name: fileOf(d.info.path), path: d.info.path, detail: `CD · ${folderOf(d.info.path)}`, acts: [change, act("Eject", remove)] };
    return d.info.problem ? { ...cd, icon: "alert", note: `The VM does not start with it: ${d.info.problem}`, tone: "text-danger" } : cd;
  }
  const { info } = d;
  const parts = [];
  if (info.size !== null) parts.push(info.allocated === null ? gb(info.size) : `${gb(info.allocated)} of ${gb(info.size)}`);
  parts.push(whereIs(info.path));
  if (info.read_only) parts.push("Read-only");
  else if (info.fixed && info.size !== null) parts.push(`Cannot be grown: ${info.fixed}`);
  const disk = { icon: "disk", name: stemOf(info.path), path: info.path, detail: parts.join(" · "), acts: [] };
  if (d.gone) return { ...disk, note: "Detached when you save", tone: "text-warning", acts: [act("Keep", () => delete d.gone)] };
  if (info.size === null) Object.assign(disk, { icon: "alert", note: "File not found", tone: "text-danger" });
  if (info.fixed === null) {
    if (size) {
      Object.assign(disk, { note: `Grows to ${size.replace("G", " GB")} when you save`, tone: "text-warning" });
      disk.acts.push(act("Don't Grow", () => delete d.drive.size));
    } else disk.acts.push(act("Grow…", () => growDisk(d)));
  }
  // limina starts from the first disk, and keeps it.
  if (d.drive.index > 0) disk.acts.push(act("Detach", () => { d.gone = true; delete d.drive.size; }));
  return disk;
}

function drawDrives(all) {
  const live = drives.filter((d) => !d.gone);
  const focused = document.activeElement?.dataset?.act;
  $("drives").replaceChildren(...drives.map((d, i) => {
    const say = describe(d, i);
    if (!say.note && live.length > 1 && d === live[0]) Object.assign(say, { note: "Starts first", tone: "text-success" });
    const at = element("li", "flex min-h-14 flex-wrap items-center gap-x-3 gap-y-2 px-4 py-2");
    const words = element("div", "min-w-48 flex-1");
    const name = element("p", "flex flex-wrap items-baseline gap-x-2");
    name.append(element("span", "font-medium wrap-anywhere", say.name));
    if (say.note) name.append(element("span", `text-help ${say.tone}`, say.note));
    words.append(name, element("p", "hint tabular-nums wrap-anywhere", say.detail));
    if (say.path) words.title = say.path;
    const buttons = element("div", "flex gap-2");
    const button = (title, label, does, glyph) => {
      const b = element("button", glyph ? "btn btn-plain btn-icon" : "btn", glyph ? "" : title);
      if (glyph) b.append(icon(glyph));
      b.type = "button";
      b.setAttribute("aria-label", label);
      b.dataset.act = `${i} ${title}`;
      b.disabled = !all;
      b.onclick = async () => {
        await does();
        update();
      };
      buttons.append(b);
      return b;
    };
    if (all) {
      const swap = (to) => () => {
        drives.splice(to, 0, ...drives.splice(i, 1));
        // The row that was moved keeps the focus.
        requestAnimationFrame(() => $("drives").children[to]?.querySelector("button:not(:disabled)")?.focus());
      };
      if (drives.length > 1) {
        button("Up", `Start from ${say.name} earlier`, swap(i - 1), "up").disabled = i === 0;
        button("Down", `Start from ${say.name} later`, swap(i + 1), "down").disabled = i === drives.length - 1;
      }
      for (const act of say.acts) button(act.title, `${act.title} ${say.name}`, act.does);
    }
    at.append(icon(say.icon), words, buttons);
    return at;
  }));
  if (!drives.length) $("drives").append(element("li", "p-4 text-muted", "This VM has no disk or CD-ROM drive."));
  if (focused) document.querySelector(`[data-act="${CSS.escape(focused)}"]`)?.focus();
}

// Ask for one value in a dialog. Answers it, or null. `check` says what is wrong with it, and
// `warn` what to think of.
function enter({ title, label, value = "", placeholder = "", unit = "", hint, go, check, warn }) {
  const input = $("enter-value");
  $("enter-title").textContent = title;
  $("enter-label").textContent = label;
  $("enter-unit").textContent = unit;
  $("enter-hint").textContent = hint;
  $("enter-go").textContent = go;
  Object.assign(input, { value, placeholder, inputMode: unit ? "numeric" : "text" });
  input.oninput = () => {
    const text = input.value.trim();
    input.setCustomValidity(text ? check(text) || "" : "");
    $("enter-warning").textContent = (text && !input.validationMessage && warn?.(text)) || "";
  };
  input.oninput();
  const dialog = $("enter");
  dialog.returnValue = "";
  $("enter-go").value = "yes";
  dialog.showModal();
  input.select();
  return new Promise((done) => dialog.addEventListener("close", () => done(dialog.returnValue === "yes" ? input.value.trim() : null), { once: true }));
}
$("enter-cancel").onclick = () => $("enter").close();

const wholeGb = (text, least) => (/^\d{1,6}$/.test(text) && Number(text) >= least ? "" : `Type a whole number of GB, ${least} or more.`);
const roomFor = (more) => shown.mac.free !== null && more * GB > shown.mac.free && `The Mac has ${gb(shown.mac.free)} free. The disk takes room only as it fills, and the VM pauses if there is none left.`;

async function growDisk(d) {
  const least = Math.floor(d.info.size / GB) + 1;
  const now = d.info.size / GB;
  const to = await enter({
    title: `Grow ${stemOf(d.info.path)}`, label: "New size", unit: "GB", go: "Grow on Save", value: String(least - 1 + Math.max(8, Math.ceil(now / 2))),
    hint: `It is ${gb(d.info.size)} now, and cannot be made smaller again. The guest sees the new space as unused: its partition and file system have to be grown there.`,
    check: (text) => wholeGb(text, least), warn: (text) => roomFor(text - now),
  });
  if (to) d.drive.size = `${Number(to)}G`;
}

async function enterPath(what, title, go, done) {
  const cd = what === "cd";
  const path = await enter({
    title, go, label: cd ? "ISO image on the Mac" : "Disk image on the Mac", placeholder: cd ? "/Users/me/Downloads/debian.iso" : "/Users/me/data.raw",
    hint: cd ? "Its whole path. The guest can only read it." : "Its whole path. The guest can write to it, and it stays where it is.",
    check: (text) => (text.startsWith("/") ? "" : "Type the whole path, starting with /."),
  });
  if (path) done(path);
}

$("add-menu").addEventListener("beforetoggle", (event) => {
  if (event.newState !== "open") return;
  const at = $("add").getBoundingClientRect();
  Object.assign($("add-menu").style, { left: "auto", right: `${document.documentElement.clientWidth - at.right}px`, top: `${at.bottom + 4}px`, bottom: "auto" });
});
for (const item of $("add-menu").children) item.addEventListener("click", () => $("add-menu").hidePopover());
$("scroll").addEventListener("scroll", () => $("add-menu").hidePopover(), { passive: true });

$("add-new").onclick = async () => {
  const size = await enter({ title: "New disk", label: "Size", unit: "GB", go: "Add", value: "32", hint: "Empty space for the machine. It takes room on the Mac only as the guest fills it.", check: (text) => wholeGb(text, 1), warn: roomFor });
  if (size) drives.push({ drive: { kind: "new-disk", size: `${Number(size)}G` } });
  update();
};
$("add-image").onclick = async () => {
  await enterPath("disk", "Add a disk image", "Add", (path) => drives.push({ drive: { kind: "attach-disk", path } }));
  update();
};
$("add-cd").onclick = async () => {
  await enterPath("cd", "Add a CD or installer", "Add", (path) => drives.push({ drive: { kind: "attach-cdrom", path } }));
  update();
};

// ---- Going about the page, and saving

function visit() {
  const asked = location.hash.slice(1);
  const now = SECTIONS.some((s) => s.id === asked) ? asked : "general";
  SECTIONS.forEach((s, i) => {
    $(`section-${s.id}`).hidden = s.id !== now;
    $("sections").children[i].toggleAttribute("aria-current", s.id === now);
    if (s.id === now) $("sections").children[i].setAttribute("aria-current", "page");
  });
  $("scroll").scrollTop = 0;
}
addEventListener("hashchange", () => shown && visit());

function fail(e) {
  const at = $("error");
  if (e instanceof SignedOut) {
    const link = element("a", "", "Sign in");
    link.href = "/";
    link.target = "_top";
    link.target = "_blank";
    at.replaceChildren("You are signed out. ", link, " in another tab: what you changed here is kept.");
  } else at.textContent = why(e);
  at.scrollIntoView({ block: "nearest" });
}

// Save what was changed. Answers whether it was, or there was nothing to.
async function save() {
  if (!isDirty()) return true;
  for (const [row, { input }] of inputs) {
    if (input.disabled || input.closest("[hidden].setting") || input.checkValidity()) continue;
    location.hash = SECTIONS.find((s) => s.rows.includes(row)).id;
    visit();
    input.reportValidity();
    return false;
  }
  $("error").textContent = "";
  saving = true;
  update();
  let error = null;
  try {
    const answer = await call("POST", vm.path("settings"), { revision: shown.revision, change: changes() });
    saving = false;
    take(answer);
    $("unsaved").textContent = "";
    $("status").textContent = "Saved. Changes apply the next time the VM starts.";
  } catch (e) {
    error = e;
    saving = false;
    // A disk may have grown before what failed.
    const now = await call("GET", vm.path("settings")).catch(() => null);
    if (now && now.revision === shown.revision) {
      shown.open = now.open;
      for (const d of drives) {
        if (d.drive.kind !== "disk") continue;
        d.info = now.disks[d.drive.index];
        if (d.drive.size && parseInt(d.drive.size, 10) * GB <= d.info.size) delete d.drive.size;
      }
    }
    update();
    fail(e);
  }
  return error === null;
}

$("form").onsubmit = (event) => {
  event.preventDefault();
  if (!$("save").disabled) save();
};

async function load() {
  try {
    take(await call("GET", vm.path("settings")));
    $("error").textContent = "";
  } catch (e) {
    fail(e);
  }
}
$("revert").onclick = load;

// Whether the page may be left: what is not saved is asked about first. The main page asks this too.
async function mayLeave() {
  if (!isDirty()) return true;
  const answer = await ask(`Save the changes to ${$("name").textContent}?`, "If you don't save, your changes are lost.", "Save", { other: "Don't Save" });
  if (answer !== "other" && !(answer === "yes" && (await save()))) return false;
  shown = null;
  return true;
}
$("back").onclick = async (event) => {
  event.preventDefault();
  if (await mayLeave()) location.href = "/";
};
addEventListener("beforeunload", (event) => isDirty() && event.preventDefault());

// The VM can be started and stopped elsewhere meanwhile.
async function watch() {
  try {
    const { vms } = await call("GET", vm.list);
    const now = vms.find((v) => v.id === vm.id)?.state || null;
    const [word] = STATES[now] || [""];
    $("state").hidden = !now;
    $("state").dataset.state = now || "";
    $("state-word").textContent = word;
    if (shown && state !== now && !saving) {
      const answer = await call("GET", vm.path("settings"));
      state = now;
      if (isDirty()) {
        shown.open = answer.open;
        update();
      } else if (!document.querySelector("dialog[open]")) take(answer);
    }
    state = now;
  } catch {
    // Said when something is asked for.
  }
  setTimeout(watch, REFRESH_MS);
}

load().then(watch);
