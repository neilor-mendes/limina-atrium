// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// A VM's hardware and options, by the rules of limina's own Settings window: nothing is written until
// Save. Both tabs are this one page, so that what was changed in one is there in the other.
"use strict";

// It is a tab of the main page, and says nothing of which VM it is for.
if (!framed) location.replace(here().page("hardware"));

const REFRESH_MS = 2000;
const GB = 2 ** 30;
const vm = here();

// As the server last told them, and the same in the form's own values.
let shown = null;
let role = "viewer";
// Whether it starts at login: { on, atrium }, or null on a server that does not know.
let login = null;
// When it is started and shut down by itself: { hours, next_start, next_stop }, or null likewise.
let hours = null;
let base = {};
// What the form holds, by setting.
let form = {};
// The drives, in the order the VM tries them: {drive, info} with what is asked of the server, and
// what it said of one the VM has. `gone` is one that Save detaches.
let drives = [];
// The networks after the first: {key, index} with the setting in the form that holds each, and its
// place among those the VM has. `gone` is one that Save removes.
let cards = [];
// The folders of the Mac the guest has: {share, problem}, and `was` what one the VM has is now.
// `gone` is one that Save removes. Null on a server that does not know them.
let folders = null;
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

// Every device and option, with the settings its dialog has; `say` is what its row tells, in parts.
// `outside` is a setting a suspended VM lets change, `off` says why another cannot be used, and `warn`
// what to think of before saving what is typed.
const DEVICES = [
  {
    tab: "hardware", id: "processors", title: "Processors", icon: "cpu", say: (v) => [many(v.cpus, "virtual CPU"), `reclaim ${titleOf("cpu_reclaim", v).toLowerCase()}`],
    rows: [
      { key: "cpus", label: "Virtual CPUs", kind: "number", min: 1, max: 255, note: () => `of ${shown.mac.cpus} on the Mac`, help: "How many CPUs the guest sees.", warn: (v) => v > shown.mac.cpus && `More than the Mac's ${shown.mac.cpus}. It works, and is only slower.` },
      { key: "cpu_reclaim", label: "CPU reclaim", kind: "choice", outside: true, help: "Hands idle virtual CPUs back to the Mac.", options: () => choices(["disabled", "Off", "all virtual CPUs are always available."], ["light", "Light", "keeps at least half of them online."], ["moderate", "Moderate", "goes down to two."], ["aggressive", "Aggressive", "goes down to a single one."]) },
    ],
  },
  {
    tab: "hardware", id: "memory", title: "Memory", icon: "mem", say: (v) => [`Up to ${sizeOf(v.memory)}`, `reclaim ${titleOf("reclaim", v).toLowerCase()}`],
    rows: [
      { key: "memory", label: "Memory", kind: "short", note: () => (shown.mac.memory ? `of ${gb(shown.mac.memory)} on the Mac` : ""), help: "The most RAM the guest can have, such as 8G or 512M. It starts smaller and grows as Linux needs it.", warn: (v) => memoryBytes(v) !== null && memoryBytes(v) < 256 * 2 ** 20 ? `That is ${gb(memoryBytes(v))}, too little to start. For gigabytes add a G, as in 4G.` : shown.mac.memory && memoryBytes(v) >= shown.mac.memory && "As much as the whole Mac has, or more. The Mac and the VM both slow down when the guest fills it." },
      { key: "reclaim", label: "Reclaim", kind: "choice", outside: true, help: "How readily idle guest memory goes back to the Mac.", options: () => choices(["disabled", "Disabled", "only memory the guest frees goes back."], ["light", "Light", "takes memory back only when the Mac runs short."], ["moderate", "Moderate", "leaves the guest a disk cache of an eighth of its memory, and less as the Mac runs short."], ["aggressive", "Aggressive", "takes back everything the guest is not using whenever it is idle."]) },
    ],
  },
  {
    tab: "hardware", id: "network", title: "Network", icon: "network", say: (v) => [titleOf("network", v), v.network === "nat" ? (v.ssh_port ? `SSH on port ${v.ssh_port}` : "SSH port automatic") : ""],
    rows: [
      { key: "network", label: "Network", kind: "choice", help: "How the guest reaches the network.", options: () => [...choices(["none", "None", "no network device."]), ...networkChoices("network", "You reach the guest through the SSH port.")] },
      { key: "ssh_port", label: "SSH port", kind: "number", min: 0, max: 65535, outside: true, off: () => form.network !== "nat" && "Used with NAT.", note: () => "0 = automatic", help: "The port on the Mac forwarded to the guest's SSH, with NAT." },
    ],
  },
  {
    tab: "hardware", id: "display", title: "Display", icon: "display", say: (v) => [v.window ? "Window on the Mac" : v.screen ? "Screen without a window" : "No screen", v.display_mode === "fixed" ? v.fixed_size.replace("x", " × ") : titleOf("display_mode", v), v.metal_transport ? "Metal transport" : ""],
    rows: [
      { key: "window", label: "Window", kind: "check", text: "Open a window on the Mac", help: "When the VM starts. Without one it runs in the background." },
      { key: "screen", label: "Screen", kind: "check", text: "Give it a screen all the same", show: () => !form.window, help: "To see and use from here. Without one the VM is reached by its console or SSH. Needs a Limina that knows this setting." },
      { key: "display_mode", label: "Resolution", kind: "choice", help: "How the guest's resolution follows the window.", options: () => choices(["host", "Match Host", "the resolution of the screen the window is on; full screen fits exactly."], ["dynamic", "Dynamic", "follows the window as it is resized."], ["fixed", "Fixed Size", "one resolution, set at boot, that never changes."]) },
      { key: "fixed_size", label: "Fixed size", kind: "choice", off: () => form.display_mode !== "fixed" && "Used with Fixed Size.", help: "The guest's resolution.", options: () => [...new Set([...(shown.resolution.includes("x") ? [shown.resolution] : []), ...shown.mac.resolutions])].map((r) => ({ value: r, title: r.replace("x", " × ") })) },
      { key: "metal_transport", label: "GPU", kind: "check", text: "Metal transport", off: () => !shown.metal_possible && "Not available: this VM's GPU is software 2D only.", help: "Experimental: Limina's own GPU transport to Metal. Only a guest with Limina's GPU drivers uses it." },
    ],
  },
  {
    tab: "hardware", id: "serial", title: "Serial console", icon: "term", say: (v) => [titleOf("serial_console", v)],
    rows: [
      { key: "serial_console", label: "Serial console", kind: "choice", help: "Where Linux prints, and offers a login. The serial line is what Console shows here.", options: () => choices(["off", "Display only"], ["both", "Display and serial"], ["only", "Serial only"]) },
    ],
  },
  {
    tab: "hardware", id: "tpm", title: "TPM", icon: "shield", say: (v) => [v.tpm ? "On" : "Off"],
    rows: [
      { key: "tpm", label: "TPM 2.0", kind: "check", text: "Enabled", help: "A virtual TPM the guest can seal secrets to, like disk-encryption keys.", extra: resetButton },
    ],
  },
  {
    tab: "hardware", id: "machine", title: "Machine", icon: "sliders", say: (v) => [titleOf("machine", v), `${titleOf("ipa_granule", v)} memory pages`],
    rows: [
      { key: "machine", label: "Machine", kind: "choice", help: "How the hardware is described to the guest.", options: () => choices(["acpi", "ACPI", "what PCs and Arm servers use. A stock guest gets its power and sleep buttons, the TPM and the battery through it."], ["device-tree", "Device tree", "the older Arm description."]) },
      { key: "ipa_granule", label: "Memory pages", kind: "choice", help: "Must suit the page size of the guest's kernel.", options: () => choices(["4k", "4 KB", "suits any guest."], ["16k", "16 KB", "only for a guest kernel with 16 KB pages. It runs a few percent faster."]) },
    ],
  },
  {
    tab: "options", id: "name", title: "Name", icon: "general", say: (v) => [v.name || shown.folder],
    rows: [
      { key: "name", label: "Name", kind: "text", outside: true, help: "Shown here, in Limina's control center and in the VM's window.", setup: (at) => ((at.maxLength = 100), (at.placeholder = shown.folder)) },
    ],
  },
  {
    tab: "options", id: "colour", title: "Colour", icon: "theme", say: (v) => [titleOf("colour", v)],
    rows: [
      { key: "colour", label: "Colour", kind: "choice", outside: true, options: () => [...choices(["", "Automatic"]), ...COLOURS.map((c) => ({ value: c, title: capital(c) }))], help: "Its colour in Limina's control center. Automatic gives it one no other machine has." },
    ],
  },
  {
    tab: "options", id: "nested", title: "Nested VMs", icon: "all", say: (v) => [v.nested_virt ? "On" : shown.mac.nested ? "Off" : "Off (needs an M3 or later)"],
    rows: [
      { key: "nested_virt", label: "Nested VMs", kind: "check", text: "Allow VMs inside this VM", off: () => !shown.mac.nested && "Not available: needs a Mac with an M3 or later.", help: "Lets the guest run virtual machines of its own. Everything in it runs slower, even when none does." },
    ],
  },
  {
    tab: "options", id: "notch", title: "Notch", icon: "display", say: (v) => [titleOf("notch", v)],
    rows: [
      { key: "notch", label: "Notch", kind: "choice", help: "Full screen on a MacBook's built-in display.", options: () => choices(["avoid", "Avoid", "keeps the guest below the camera housing."], ["extend", "Use Full Screen", "gives the guest the whole panel; the housing covers part of its top edge."]) },
    ],
  },
  {
    tab: "options", id: "edge", title: "Edge hold", icon: "right", say: (v) => [titleOf("edge_hold", v)],
    rows: [
      { key: "edge_hold", label: "Edge hold", kind: "choice", help: "How firmly the pointer stays in a full-screen guest. Limina needs the Accessibility permission for it.", options: () => choices(["off", "Off", "the pointer is free, as in a window."], ["light", "Light", "hold for 0.15 s at the top edge."], ["standard", "Standard", "hold for 0.30 s at the top edge."], ["firm", "Firm", "hold for 0.60 s at the top edge."]) },
    ],
  },
  {
    tab: "options", id: "sound", title: "Sound", icon: "sliders", say: (v) => [!shown.snd ? "No sound device" : v.snd_short_steps ? "In step with video" : "As the guest sets it up"],
    rows: [
      { key: "snd_short_steps", label: "Sound", kind: "check", text: "Keep in step with video", off: () => !shown.snd && "Not available: this VM has no sound device.", help: "Sets up shorter sound steps in the guest at each start. For one without Limina's tools." },
    ],
  },
];
const ROWS = DEVICES.flatMap((d) => d.rows);
const titleOf = (key, values) => ROWS.find((r) => r.key === key).options().find((o) => o.value === values[key])?.title || "";

// The kinds of network there are for the one in the form's `key`.
function networkChoices(key, reach) {
  const nets = choices(["nat", "NAT", `shares the Mac's connection. ${reach}`]);
  const tip = "joins this interface's network with an address from its router, like another machine there. Goes around the Mac's VPN.";
  for (const u of shown.mac.uplinks) nets.push({ value: `bridged:${u.name}`, title: `Bridged: ${u.label}`, tip });
  // The one it is on now, though the Mac does not offer it at the moment.
  const was = base[key];
  if (was && was !== "none" && !nets.some((n) => n.value === was)) {
    const name = was.slice("bridged:".length);
    nets.push({ value: was, title: name ? `Bridged: ${name} (not available now)` : "Bridged: no interface chosen", tip: "the VM cannot start until an interface is chosen." });
  }
  return nets;
}

// A network as the form has it, and as the server does.
const netValue = (net) => (net.mode === "bridged" ? `bridged:${net.uplink || ""}` : net.mode);
function netOf(value) {
  const [mode, uplink] = value.split(":");
  return mode === "bridged" ? { mode, uplink } : { mode };
}

// A network after the first, as a device.
function cardDevice(card) {
  const options = () => networkChoices(card.key, "The SSH port is the first network's.");
  return {
    id: card.key, title: `Network ${cards.indexOf(card) + 2}`, icon: "network",
    say: (v) => [options().find((o) => o.value === v[card.key])?.title || ""],
    rows: [{ key: card.key, label: "Network", kind: "choice", help: "Another network device. The guest sets it up as its own. Needs a Limina that gives a VM several.", options }],
  };
}

// The server's settings as the form has them.
function valuesOf(s) {
  const fixed = s.resolution.includes("x");
  const values = { name: s.name || "", colour: s.colour || "", display_mode: fixed ? "fixed" : s.resolution, fixed_size: fixed ? s.resolution : s.mac.resolutions[0] };
  values.network = netValue(s.network);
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
  if (what.network) what.network = netOf(what.network);
  const nets = cards.filter((c) => !c.gone).map((c) => ({ index: c.index, ...netOf(form[c.key]) }));
  if (cards.some((c) => c.gone || c.index === undefined || form[c.key] !== base[c.key])) what.more_networks = nets;
  // Kept with the VM, and used when it has NAT again.
  if (form.network !== "nat") delete what.ssh_port;
  if (resetTpm) what.reset_tpm = true;
  const wanted = drives.filter((d) => !d.gone).map((d) => d.drive);
  if (JSON.stringify(wanted) !== JSON.stringify(shown.order)) what.drives = wanted;
  if (folders) {
    const shared = folders.filter((f) => !f.gone).map((f) => f.share);
    if (JSON.stringify(shared) !== JSON.stringify(shown.shares.map(shareOf))) what.shares = shared;
  }
  return what;
}
const shareOf = ({ name, path, read_only }) => ({ name, path, read_only });

const isDirty = () => shown !== null && Object.keys(changes()).length > 0;

// Take what the server says as what there is, and drop what was typed.
// Nothing is open to a key that may only look.
async function read() {
  const answer = await call("GET", vm.path("settings"));
  return may(role, "administrator") ? answer : { ...answer, open: "nothing" };
}

function take(answer) {
  shown = answer;
  base = valuesOf(answer);
  cards = (answer.more_networks || []).map((net, index) => {
    base[`network-${index}`] = netValue(net);
    return { key: `network-${index}`, index };
  });
  form = { ...base };
  resetTpm = false;
  folders = answer.shares?.map((s) => ({ share: shareOf(s), was: shareOf(s), problem: s.problem })) ?? null;
  drives = answer.order.map((place) => ({ drive: { ...place }, info: answer[`${place.kind}s`][place.index] }));
  draw();
}

// The dialog that is open: its settings' elements.
const inputs = new Map();

function settingRow(row) {
  const at = element("div");
  const label = element(row.kind === "check" ? "p" : "label", "label", row.label);
  const side = element("div", "min-w-0");
  const control = element("div", "control");
  side.append(control);
  at.append(label, side);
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
    input.className = row.kind === "number" || row.kind === "short" ? "field max-w-28" : "field";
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

async function deleteVm() {
  const text = "It goes to the Trash on its Mac with the disks in its folder; images elsewhere stay where they are. The space is free again once the Trash is emptied there.";
  if (!(await ask(`Delete ${shown.name || shown.folder}?`, text, "Move to Trash", { danger: true }))) return;
  try {
    await call("POST", vm.path("delete"));
    shown = null;
    top.location.href = "/";
  } catch (e) {
    fail(e);
  }
}

// Decide everything in the open dialog that follows from what it holds and the VM's state.
function update() {
  const open = shown.open;
  for (const [row, { input, at, swatch, help, tip, warning, lock }] of inputs) {
    at.hidden = row.show ? !row.show() : false;
    const off = row.off?.();
    input.disabled = Boolean(off) || open === "nothing" || (open === "outside" && !row.outside);
    help.textContent = off || row.help || "";
    const option = row.kind === "choice" && !off && row.options().find((o) => o.value === form[row.key]);
    tip.textContent = option?.tip ? `${option.title}: ${option.tip}` : "";
    warning.textContent = (!off && form[row.key] !== null && row.warn?.(form[row.key])) || "";
    lock.textContent = open === "outside" && !row.outside ? "Locked while the VM is suspended." : "";
    if (swatch) swatch.className = form.colour ? `size-4 shrink-0 rounded-full bg-vm-${form.colour}` : "";
  }
  const reset = document.getElementById("reset-tpm");
  if (reset) {
    reset.disabled = open !== "all" || resetTpm || !shown.tpm_state;
    reset.textContent = resetTpm ? "Will Reset on Save" : "Reset TPM…";
    reset.title = shown.tpm_state ? "" : "Nothing to reset yet: the TPM is made the first time the VM starts with it on.";
  }
}

// A dialog about one device. What is changed in it is dropped again by Cancel.
async function editDevice(device) {
  const before = { form: { ...form }, resetTpm, drives: [...drives] };
  inputs.clear();
  $("device-title").textContent = device.title;
  const list = device.rows.map(settingRow);
  if (device === ORDER) list.push(element("ul", "divide-y divide-line rounded-control ring-1 ring-line"), element("p", "hint", "The VM starts from the first of these that has something to start."));
  $("device-rows").replaceChildren(...list);
  if (device === ORDER) drawOrder();
  update();
  const dialog = $("device");
  dialog.returnValue = "";
  dialog.showModal();
  await new Promise((done) => dialog.addEventListener("close", done, { once: true }));
  inputs.clear();
  $("device-rows").replaceChildren();
  const agreed = dialog.returnValue === "yes";
  if (!agreed) ({ form, resetTpm, drives } = before);
  draw();
  return agreed;
}
$("device-cancel").onclick = () => $("device").close();

// The drives in the order the VM tries them, in the dialog.
const ORDER = { tab: "options", id: "order", title: "Start order", icon: "up", rows: [] };
function drawOrder(focus) {
  const live = drives.filter((d) => !d.gone);
  const move = (i, by) => () => {
    const [from, to] = [drives.indexOf(live[i]), drives.indexOf(live[i + by])];
    [drives[from], drives[to]] = [drives[to], drives[from]];
    drawOrder([i + by, by]);
  };
  const button = (i, by, glyph, label, last) => {
    const at = h("button", { type: "button", class: "btn btn-plain btn-icon", "aria-label": label, disabled: last }, icon(glyph));
    at.onclick = move(i, by);
    return at;
  };
  const list = $("device-rows").querySelector("ul");
  list.replaceChildren(...live.map((d, i) => h("li", { class: "flex h-12 items-center gap-3 px-3" }, h("span", { class: "text-muted" }, `${i + 1}.`), h("span", { class: "min-w-0 flex-1 truncate" }, h("b", { class: "font-medium" }, nameOf(d)), ` ${describe(d).file}`), button(i, -1, "up", `${nameOf(d)} earlier`, i === 0), button(i, 1, "down", `${nameOf(d)} later`, i === live.length - 1))));
  // The row that was moved keeps the focus.
  if (focus) (list.children[focus[0]].querySelector(`button:${focus[1] < 0 ? "first" : "last"}-of-type:not(:disabled)`) || list.children[focus[0]].querySelector("button:not(:disabled)"))?.focus();
}

// ---- The tables

let tab = "hardware";
let chosen = "";

// What is different from before, when it is saved.
function pendingOf(device) {
  const was = device.say(base);
  const now = device.say(form);
  if (device.rows.every(({ key }) => form[key] === base[key]) && !(device.id === "tpm" && resetTpm)) return "";
  const parts = now.filter((part, i) => part && part !== was[i]);
  if (device.id === "tpm" && resetTpm) parts.push("Reset");
  return `${(parts.length ? parts : now.filter(Boolean)).join(" · ")} when you save`;
}

const orderOf = (list) => list.map(nameOf).join(", ");
// The start order, where it is not only that drives came at the end, or went.
function orderPending() {
  const live = drives.filter((d) => !d.gone);
  const index = (d) => shown.order.findIndex((p) => p.kind === d.drive.kind && p.index === d.drive.index);
  const places = live.map((d) => (index(d) < 0 ? Infinity : index(d)));
  return places.some((place, i) => i && place < places[i - 1]) ? `${orderOf(live)} when you save` : "";
}

// The rows of a tab: what each is, tells, will be, and the buttons for it.
function rowsOf(which) {
  const editing = (device) => [{ title: "Edit…", does: () => editDevice(device), locked: shown.open === "nothing" }];
  const out = DEVICES.filter((d) => d.tab === which).map((device) => ({ id: device.id, icon: device.icon, name: device.title, parts: device.say(base).filter(Boolean), swatch: device.id === "colour" && base.colour, note: pendingOf(device), acts: editing(device) }));
  if (which === "options") {
    const was = shown.order.map((place) => ({ drive: place }));
    out.splice(2, 0, { id: "order", icon: "up", name: "Start order", parts: [orderOf(was) || "No drives"], note: orderPending(), acts: [{ title: "Edit…", does: () => editDevice(ORDER), locked: shown.open !== "all" || drives.length < 2 }] });
    return [...out, { id: "location", icon: "disk", name: "Location on the Mac", parts: [shown.location], note: "", acts: [] }];
  }
  const rank = (d) => ({ disk: d.drive.index, "new-disk": 1000, "attach-disk": 1000, cdrom: 2000 + d.drive.index, "attach-cdrom": 3000 })[d.drive.kind];
  const first = drives.find((d) => !d.gone);
  const listed = [...drives].sort((a, b) => rank(a) - rank(b)).map((d) => {
    const say = describe(d);
    const starts = drives.length > 1 && d === first && !say.note;
    return { ...say, id: idOf(d), name: nameOf(d), parts: [...say.parts, starts && "starts first"].filter(Boolean), acts: say.acts.map((act) => ({ ...act, locked: shown.open !== "all" })) };
  });
  out.splice(out.findIndex((r) => r.id === "network") + 1, 0, ...forwardsRow(), ...cards.map(describeCard), ...(folders || []).map(describeFolder));
  out.splice(2, 0, ...listed);
  return out;
}

// The ports forwarded to the guest. They are saved by their own dialog, as a running VM takes them
// too. A server that does not know them says nothing of them.
function forwardsRow() {
  if (!shown.forwards) return [];
  const nat = shown.network.mode === "nat";
  const parts = shown.forwards.map((f) => `${f.host} → ${f.guest}`);
  return [{ id: "forwards", icon: "right", name: "Port forwarding", parts: [nat ? parts.join(", ") || "None" : "Needs a NAT network"], note: "", acts: [{ title: "Edit…", does: editForwards, locked: !nat || !may(role, "administrator") }] }];
}

function forwardRow(f = { host: "", guest: "" }) {
  const port = (value, label, min) => h("input", { class: "field", type: "number", min, max: 65535, required: true, value: String(value), "aria-label": label });
  const at = h("li", { class: "grid grid-cols-[1fr_auto_1fr_auto] items-center gap-2" }, port(f.host, "Port on the Mac", 1024), icon("right", "text-muted"), port(f.guest, "Port in the guest", 1), h("button", { type: "button", class: "btn btn-plain btn-icon", "aria-label": "Remove this port" }, icon("close")));
  at.querySelector("button").onclick = () => (at.remove(), drawForwards());
  return at;
}
function drawForwards() {
  const none = !$("forwards-list").children.length;
  $("forwards-heads").hidden = none;
  $("forwards-none").hidden = !none;
}
function editForwards() {
  $("forwards-list").replaceChildren(...shown.forwards.map(forwardRow));
  $("forwards-error").textContent = "";
  $("forwards-save").disabled = false;
  drawForwards();
  $("forwards").showModal();
  return new Promise((done) => $("forwards").addEventListener("close", done, { once: true }));
}
$("forwards-add").onclick = () => {
  $("forwards-list").append(forwardRow());
  drawForwards();
  $("forwards-list").lastChild.querySelector("input").focus();
};
$("forwards-cancel").onclick = () => $("forwards").close();
$("forwards-form").onsubmit = async (event) => {
  event.preventDefault();
  const forwards = [...$("forwards-list").children].map((at) => {
    const [host, guest] = [...at.querySelectorAll("input")].map((one) => Number(one.value));
    return { host, guest };
  });
  $("forwards-error").textContent = "";
  $("forwards-save").disabled = true;
  try {
    const now = await call("POST", vm.path("forwards"), { forwards });
    // What else was changed on the page is still to be saved.
    Object.assign(shown, { forwards: now.forwards, revision: now.revision });
    $("forwards").close();
  } catch (e) {
    $("forwards-error").textContent = e instanceof SignedOut ? "You are signed out. Sign in again in another tab." : why(e);
  } finally {
    $("forwards-save").disabled = false;
  }
};

function describeCard(card) {
  const device = cardDevice(card);
  const isNew = card.index === undefined;
  const act = (title, does) => ({ title, does, locked: shown.open !== "all" });
  const remove = () => (isNew ? cards.splice(cards.indexOf(card), 1) : (card.gone = true));
  return {
    id: card.key, icon: device.icon, name: device.title,
    parts: [...device.say(isNew ? form : base), form.network === "none" && "off, as the first is"].filter(Boolean),
    note: isNew ? "Added when you save" : card.gone ? "Removed when you save" : pendingOf(device),
    acts: card.gone ? [act("Keep", () => delete card.gone)] : [act("Edit…", () => editDevice(device)), act("Remove", remove)],
  };
}

// ---- Shared folders

const folderParts = ({ name, path, read_only }) => [path, `at /media/${name}`, read_only ? "read-only" : "the guest can change it"];
function describeFolder(folder) {
  const { share, was, problem } = folder;
  const act = (title, does) => ({ title, does, locked: shown.open !== "all" });
  const remove = () => (was ? (folder.gone = true) : folders.splice(folders.indexOf(folder), 1));
  const changed = was && folderParts(share).filter((part, i) => part !== folderParts(was)[i]).join(" · ");
  const say = { id: folderId(folder), icon: "folder", name: `Shared folder ${folders.indexOf(folder) + 1}`, path: share.path, parts: folderParts(was || share) };
  if (folder.gone) return { ...say, note: "Removed when you save", acts: [act("Keep", () => delete folder.gone)] };
  const acts = [act("Edit…", () => editFolder(folder)), act("Remove", remove)];
  if (problem && was.path === share.path) return { ...say, icon: "alert", note: `The VM does not start with it: ${problem}`, tone: "text-danger", pending: Boolean(changed), acts };
  return { ...say, note: !was ? "Added when you save" : changed ? `${changed} when you save` : "", acts };
}
const folderIds = new WeakMap();
let lastFolder = 0;
function folderId(folder) {
  if (!folderIds.has(folder)) folderIds.set(folder, `share ${++lastFolder}`);
  return folderIds.get(folder);
}

const shareName = (path) => (path.replace(/\/+$/, "").split("/").pop() || "").replace(/[^A-Za-z0-9_-]/g, "-").slice(0, 29);
// Edit one in the dialog, or a new one. Answers whether OK was pressed.
function editFolder(folder) {
  const [path, name, write, dialog] = ["share-path", "share-name", "share-write", "share"].map($);
  path.value = folder.share.path;
  name.value = folder.share.name;
  write.checked = !folder.share.read_only;
  const others = folders.filter((f) => f !== folder && !f.gone).map((f) => f.share.name);
  // It is called as the folder until another name is typed.
  let own = Boolean(name.value) && name.value !== shareName(path.value);
  const look = () => {
    path.setCustomValidity(!path.value.trim() || path.value.trim().startsWith("/") ? "" : "Type the whole path, starting with /.");
    name.setCustomValidity(/[^A-Za-z0-9_-]/.test(name.value) ? "Use letters, digits, - and _." : others.includes(name.value) ? "Another shared folder has this name." : "");
    $("share-name-hint").textContent = `In the guest it is at /media/${name.value || "…"}, where Limina's agent runs.`;
  };
  path.oninput = () => {
    if (!own) name.value = shareName(path.value.trim());
    look();
  };
  name.oninput = () => {
    own = Boolean(name.value);
    look();
  };
  look();
  return new Promise((done) => {
    let went = false;
    $("share-form").onsubmit = (event) => {
      event.preventDefault();
      folder.share = { name: name.value, path: path.value.trim(), read_only: !write.checked };
      went = true;
      dialog.close();
    };
    dialog.addEventListener("close", () => done(went), { once: true });
    dialog.showModal();
    path.focus();
  });
}
$("share-cancel").onclick = () => $("share").close();
$("add-share").onclick = async () => {
  const folder = { share: { name: "", path: "", read_only: true } };
  if (!(await editFolder(folder))) return;
  folders.push(folder);
  chosen = folderId(folder);
  draw();
};

function draw() {
  if (!shown) return;
  const open = shown.open;
  const rows = rowsOf(tab);
  const now = rows.find((r) => r.id === chosen);
  const acts = now?.acts.length ? now.acts : [{ title: "Edit…", locked: true }];
  const tools = acts.map((act, i) => h("button", { type: "button", class: "btn", "data-act": i, disabled: saving || act.locked }, act.title));
  if (tab === "hardware") tools.unshift(h("button", { type: "button", class: "btn", id: "add", popovertarget: "add-menu", disabled: saving || open !== "all" }, icon("plus"), "Add"));
  const body = rows.map((r) => row(r.id, [
    h("button", { type: "button", class: "flex cursor-pointer items-center gap-2 font-medium", "data-pick": r.id, "aria-pressed": String(r.id === chosen) }, icon(r.icon, "text-muted"), r.name),
    h("span", { class: "wrap-anywhere whitespace-normal", title: r.path }, r.swatch && h("span", { class: `mr-2 inline-block size-3 rounded-full bg-vm-${r.swatch}` }), r.parts.join(" · "), r.note && h("span", { class: `ml-3 font-medium ${r.tone || "text-warning"}` }, r.note)),
  ], { "data-row": r.id, "aria-selected": String(r.id === chosen) }));
  const starts = tab === "options" && login && h("section", { class: "panel grid grid-cols-[auto_1fr] items-center gap-x-2 p-4", "data-key": "login" }, h("input", { id: "at-login", type: "checkbox", class: "check", checked: login.on, disabled: !may(role, "administrator"), "aria-describedby": "login-hint" }), h("label", { class: "label", for: "at-login" }, "Start at login"),
    h("p", { id: "login-hint", class: "hint col-start-2" }, login.atrium ? "It starts when someone logs in on its Mac, and Atrium with them. This applies at once, without Save." : ["Atrium itself does not start at login on that Mac yet, so this has no effect. Turn that on there with ", h("code", null, "atrium login on"), "."]));
  const daily = tab === "options" && hours && hoursPanel();
  const trash = tab === "options" && h("section", { class: "panel flex flex-wrap items-center justify-between gap-4 p-4", "data-key": "delete" }, h("div", { class: "min-w-0 flex-1" }, h("h2", { class: "text-section" }, "Delete this VM"), h("p", { class: "hint" }, "It goes to the Trash on the Mac with the disks in its folder, and can be put back from there.")), h("button", { type: "button", id: "delete", class: "btn btn-danger", disabled: saving || open !== "all" }, "Move to Trash…"));
  patch($("devices"), h("div", null, h("section", { class: "panel", "data-key": tab }, h("div", { class: "flex flex-wrap gap-2 border-b border-line p-2" }, tools), table(tab === "hardware" ? ["Device", "Setting"] : ["Option", "Value"], body)), tab === "hardware" && h("p", { class: "hint", "data-key": "about" }, "Save makes, grows, attaches and detaches drives. If an image is outside the VM's own folder, a folder is shared, or a network is newly bridged, you are asked to agree to it when the VM next starts."), starts, daily, trash));

  const dirty = isDirty();
  const count = [...rowsOf("hardware"), ...rowsOf("options")].filter((r) => r.pending ?? r.note).length || 1;
  $("note").hidden = open === "all";
  const reader = !may(role, "administrator");
  $("note").textContent = reader ? "Your key lets you see these settings. An administrator's can change them." : open === "outside"
    ? "This VM is suspended, and goes on with what it was saved with. Resume it and shut it down to change the settings that are locked."
    : `The VM is ${state === "stopping" ? "shutting down" : "running"}. ${dirty ? "Your changes are kept: shut it down to save them." : "Shut it down to change its settings. Port forwarding can change while it runs."}`;
  $("status").textContent = reader ? "" : dirty ? "They apply the next time the VM starts." : "Changes apply the next time the VM starts.";
  $("unsaved").textContent = dirty ? `${many(count, "change")} not saved.` : "";
  $("save").disabled = !dirty || saving || open === "nothing";
  $("save").textContent = saving ? "Saving…" : "Save";
  $("revert").disabled = !dirty || saving;
}

$("devices").addEventListener("click", async (event) => {
  const at = event.target.closest("button, tr[data-row]");
  if (!at) return;
  if (at.id === "delete") return deleteVm();
  if (at.id === "set-hours") return editHours();
  if (at.dataset.act !== undefined) {
    await rowsOf(tab).find((r) => r.id === chosen)?.acts[at.dataset.act].does();
    return draw();
  }
  const id = at.dataset.pick || at.dataset.row;
  if (!id) return;
  chosen = id;
  draw();
});
$("devices").addEventListener("change", async (event) => {
  if (event.target.id !== "at-login") return;
  $("error").textContent = "";
  try {
    login = await call("POST", vm.path("login"), { on: event.target.checked });
  } catch (e) {
    fail(e);
  }
  draw();
});
$("devices").addEventListener("dblclick", (event) => event.target.closest("tr[data-row]") && $("devices").querySelector("[data-act]:not(:disabled)")?.click());

// ---- Running hours. They are not the VM's own settings but Atrium's, and apply at once.

// From Monday, as most weeks here begin; 0 is Sunday.
const DAYS = [[1, "Monday"], [2, "Tuesday"], [3, "Wednesday"], [4, "Thursday"], [5, "Friday"], [6, "Saturday"], [0, "Sunday"]];
function daysOf(days) {
  const has = DAYS.filter(([day]) => days.includes(day)).map(([, name]) => name);
  if (has.length === 7) return "Every day";
  return has.join() === "Monday,Tuesday,Wednesday,Thursday,Friday" ? "Monday to Friday" : has.join(", ");
}
function hoursPanel() {
  const { hours: set, next_start, next_stop } = hours;
  const at = (secs) => new Date(secs * 1000).toLocaleString([], { weekday: "short", day: "numeric", month: "short", hour: "2-digit", minute: "2-digit" });
  const does = set && [set.start && `starts at ${set.start}`, set.stop && `shuts down at ${set.stop}${set.start && set.stop < set.start ? " the next day" : ""}`].filter(Boolean).join(", ");
  const next = set && [next_start && `starts ${at(next_start)}`, next_stop && `shuts down ${at(next_stop)}`].filter(Boolean).join(", ");
  return h("section", { class: "panel flex flex-wrap items-center justify-between gap-4 p-4", "data-key": "hours" }, h("div", { class: "min-w-0 flex-1" }, h("h2", { class: "text-section" }, "Running hours"), set ? [h("p", null, `${daysOf(set.days)}: ${does}.`), h("p", { class: "hint" }, `Next: ${next}. Atrium has to be running then, and the Mac awake.`)] : h("p", { class: "hint" }, "Have Atrium start this VM, shut it down, or both, at set times.")), h("button", { type: "button", id: "set-hours", class: "btn", disabled: !may(role, "administrator") }, set ? "Change…" : "Set Hours…"));
}
function editHours() {
  const set = hours.hours;
  const now = set || { days: [1, 2, 3, 4, 5], start: "08:00", stop: "18:00" };
  $("hours-days").replaceChildren(...DAYS.map(([day, name]) => h("label", { class: "flex items-center gap-2" }, h("input", { type: "checkbox", class: "check", value: String(day), checked: now.days.includes(day) }), name)));
  for (const what of ["start", "stop"]) {
    $(`hours-${what}`).value = now[what] || "";
    $(`hours-does-${what}`).checked = Boolean(now[what]);
  }
  $("hours-none").hidden = !set;
  $("hours-error").textContent = "";
  drawHours();
  $("hours").showModal();
}
function drawHours() {
  for (const what of ["start", "stop"]) $(`hours-${what}`).disabled = !$(`hours-does-${what}`).checked;
  const [start, stop] = ["start", "stop"].map((what) => $(`hours-does-${what}`).checked && $(`hours-${what}`).value);
  $("hours-warning").hidden = !stop;
  $("hours-night").textContent = start && stop && stop < start ? "It shuts down on the day after each of these." : "";
}
async function setHours(to) {
  $("hours-error").textContent = "";
  $("hours-save").disabled = $("hours-none").disabled = true;
  try {
    hours = await call("POST", vm.path("hours"), { hours: to });
    $("hours").close();
    draw();
  } catch (e) {
    $("hours-error").textContent = why(e);
  } finally {
    $("hours-save").disabled = $("hours-none").disabled = false;
  }
}
$("hours-form").oninput = drawHours;
$("hours-cancel").onclick = () => $("hours").close();
$("hours-none").onclick = () => setHours(null);
$("hours-form").onsubmit = (event) => {
  event.preventDefault();
  const time = (what) => $(`hours-does-${what}`).checked && { [what]: $(`hours-${what}`).value };
  setHours({ days: [...$("hours-days").querySelectorAll("input:checked")].map((one) => Number(one.value)), ...time("start"), ...time("stop") });
};

// ---- Disks

const stemOf = (path) => fileOf(path).replace(/\.[^.]+$/, "");
const folderOf = (path) => path.split("/").at(-2) || "the Mac";
const whereIs = (path) => (!path.startsWith("/") || path.startsWith(`${shown.location}/`) ? "" : `linked from ${folderOf(path)}`);

// The drives asked for and not made yet have no number.
const nameOf = ({ drive: { kind, index } }) => (kind === "disk" ? `Disk ${index + 1}` : kind === "cdrom" ? (shown.cdroms.length > 1 ? `CD-ROM ${index + 1}` : "CD-ROM") : kind === "attach-cdrom" ? "CD-ROM" : "New disk");
const ids = new WeakMap();
let lastId = 0;
function idOf(d) {
  if (d.drive.index !== undefined) return `${d.drive.kind} ${d.drive.index}`;
  if (!ids.has(d)) ids.set(d, `new ${++lastId}`);
  return ids.get(d);
}

// What a drive's row says: its picture, file, parts, a note in a tone, and its buttons.
function describe(d) {
  const { kind, size, path } = d.drive;
  const act = (title, does) => ({ title, does });
  const remove = () => drives.splice(drives.indexOf(d), 1);
  const made = (glyph, file, parts, note, acts) => ({ icon: glyph, file, path, parts, note, acts });
  if (kind === "new-disk") return made("disk", "", [size.replace("G", " GB"), "in this machine"], "Made when you save", [act("Remove", remove)]);
  if (kind === "attach-disk") return made("disk", fileOf(path), [fileOf(path), whereIs(path)], "Attached when you save", [act("Remove", remove)]);
  const change = act("Change…", () => enterPath("cd", `Change ${fileOf(path || d.info.path)}`, "Change", (to) => {
    const other = { drive: { kind: "attach-cdrom", path: to } };
    drives[drives.indexOf(d)] = other;
    chosen = idOf(other);
  }));
  if (kind === "attach-cdrom") return made("cd", fileOf(path), [fileOf(path), folderOf(path)], "Attached when you save", [change, act("Eject", remove)]);
  const { info } = d;
  const file = fileOf(info.path);
  if (kind === "cdrom") {
    const cd = { icon: "cd", file, path: info.path, parts: [file, folderOf(info.path)], acts: [change] };
    if (d.gone) return { ...cd, note: "Ejected when you save", acts: [act("Keep", () => delete d.gone)] };
    cd.acts.push(act("Eject", () => (d.gone = true)));
    return info.problem ? { ...cd, icon: "alert", note: `The VM does not start with it: ${info.problem}`, tone: "text-danger", pending: false } : cd;
  }
  const parts = [file];
  if (info.size !== null) parts.push(info.allocated === null ? gb(info.size) : `${gb(info.allocated)} of ${gb(info.size)}`);
  const where = whereIs(info.path);
  if (where) parts.push(where);
  if (info.read_only) parts.push("read-only");
  else if (info.fixed && info.size !== null) parts.push(`cannot be grown: ${info.fixed}`);
  const disk = { icon: "disk", file, path: info.path, parts, acts: [] };
  if (d.gone) return { ...disk, note: "Detached when you save", acts: [act("Keep", () => delete d.gone)] };
  if (info.size === null) Object.assign(disk, { icon: "alert", note: "File not found", tone: "text-danger", pending: false });
  if (info.fixed === null) {
    disk.acts.push(act("Grow…", () => growDisk(d)));
    if (size) {
      disk.note = `Grows to ${size.replace("G", " GB")} when you save`;
      disk.acts.push(act("Don't Grow", () => delete d.drive.size));
    }
  }
  // limina starts from the first disk, and keeps it.
  if (d.drive.index > 0) disk.acts.push(act("Detach", () => { d.gone = true; delete d.drive.size; }));
  return disk;
}

// Ask for one value in a dialog. Answers it, or null. `check` says what is wrong with it, and
// `warn` what to think of.
function enter({ title, label, value = "", placeholder = "", unit = "", hint, go, check, warn, choices: offered = [] }) {
  const input = $("enter-value");
  $("enter-title").textContent = title;
  $("enter-label").textContent = label;
  $("enter-unit").textContent = unit;
  $("enter-hint").textContent = hint;
  $("enter-go").textContent = go;
  $("enter-choices").replaceChildren(...offered.map((one) => new Option(one)));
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
    hint: `It is ${gb(d.info.size)} now, and cannot be made smaller again. The guest sees the new space as unused. With Limina’s agent in it, Grow… beside the disk on the VM’s Summary gives it to the file system; else that is done in the guest.`,
    check: (text) => wholeGb(text, least), warn: (text) => roomFor(text - now),
  });
  if (to) d.drive.size = `${Number(to)}G`;
}

async function enterPath(what, title, go, done) {
  const cd = what === "cd";
  // Those the server offers can be chosen. An older one does not say where they are.
  const isos = cd ? (await call("GET", `${vm.list}/new`).catch(() => ({}))).isos || [] : [];
  const path = await enter({
    choices: isos.map((iso) => iso.path),
    title, go, label: cd ? "ISO image on the Mac" : "Disk image on the Mac", placeholder: cd ? "/Users/me/Downloads/debian.iso" : "/Users/me/data.raw",
    hint: cd ? `Its whole path${isos.length ? ", or one of the installer images there" : ""}. The guest can only read it.` : "Its whole path. The guest can write to it, and it stays where it is.",
    check: (text) => (text.startsWith("/") ? "" : "Type the whole path, starting with /."),
  });
  if (path) done(path);
}

$("add-menu").addEventListener("beforetoggle", (event) => {
  if (event.newState !== "open") return;
  const at = $("add").getBoundingClientRect();
  $("add-network").disabled = cards.filter((c) => !c.gone).length >= 7;
  $("add-share").hidden = !folders;
  $("add-share").disabled = (folders || []).filter((f) => !f.gone).length >= 8;
  Object.assign($("add-menu").style, { left: `${at.left}px`, right: "auto", top: `${at.bottom + 4}px`, bottom: "auto" });
});
for (const item of $("add-menu").children) item.addEventListener("click", () => $("add-menu").hidePopover());
$("scroll").addEventListener("scroll", () => $("add-menu").hidePopover(), { passive: true });

function add(drive) {
  drives.push({ drive });
  chosen = idOf(drives.at(-1));
  draw();
}
$("add-new").onclick = async () => {
  const size = await enter({ title: "New disk", label: "Size", unit: "GB", go: "Add", value: "32", hint: "Empty space for the machine. It takes room on the Mac only as the guest fills it.", check: (text) => wholeGb(text, 1), warn: roomFor });
  if (size) add({ kind: "new-disk", size: `${Number(size)}G` });
};
$("add-image").onclick = () => enterPath("disk", "Add a disk image", "Add", (path) => add({ kind: "attach-disk", path }));
$("add-cd").onclick = () => enterPath("cd", "Add a CD or installer", "Add", (path) => add({ kind: "attach-cdrom", path }));

// The first is the one that has the SSH port, so a VM without a network gets that one.
let newCards = 0;
$("add-network").onclick = async () => {
  if (form.network === "none") {
    chosen = "network";
    const was = form.network;
    form.network = "nat";
    if (!(await editDevice(DEVICES.find((d) => d.id === "network")))) form.network = was;
    return draw();
  }
  const card = { key: `network-new-${++newCards}` };
  const other = form.network === "nat" && shown.mac.uplinks[0];
  form[card.key] = other ? `bridged:${other.name}` : "nat";
  cards.push(card);
  chosen = card.key;
  draw();
  if (!(await editDevice(cardDevice(card)))) cards.splice(cards.indexOf(card), 1);
  draw();
};

// ---- Going about the page, and saving

// The address says the tab, and a device of it to open, as `#hardware/serial`.
function visit() {
  const [which, id] = location.hash.slice(1).split("/");
  if ((which === "options") !== (tab === "options")) chosen = "";
  tab = which === "options" ? "options" : "hardware";
  const device = id && DEVICES.find((d) => d.id === id && d.tab === tab);
  if (device) chosen = id;
  $("scroll").scrollTop = 0;
  draw();
  if (device && shown.open !== "nothing" && !document.querySelector("dialog[open]")) editDevice(device);
}
addEventListener("hashchange", () => shown && visit());

function fail(e) {
  const at = $("error");
  if (e instanceof SignedOut) {
    const link = element("a", "", "Sign in");
    link.href = "/";
    link.target = "_blank";
    at.replaceChildren("You are signed out. ", link, " in another tab: what you changed here is kept.");
  } else at.textContent = why(e);
  at.scrollIntoView({ block: "nearest" });
}

// Save what was changed. Answers whether it was, or there was nothing to.
async function save() {
  if (!isDirty()) return true;
  $("error").textContent = "";
  saving = true;
  draw();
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
    const now = await read().catch(() => null);
    if (now && now.revision === shown.revision) {
      shown.open = now.open;
      for (const d of drives) {
        if (d.drive.kind !== "disk") continue;
        d.info = now.disks[d.drive.index];
        if (d.drive.size && parseInt(d.drive.size, 10) * GB <= d.info.size) delete d.drive.size;
      }
    }
    draw();
    fail(e);
  }
  return error === null;
}

$("save").onclick = save;

async function load() {
  try {
    const first = !shown;
    role = await roleIn(await call("GET", vm.list));
    [login, hours] = await Promise.all(["login", "hours"].map((what) => call("GET", vm.path(what)).catch(() => null)));
    take(await read());
    $("error").textContent = "";
    if (first) visit();
  } catch (e) {
    fail(e);
  }
}
$("revert").onclick = load;

// Whether the page may be left: what is not saved is asked about first. The main page asks this too.
async function mayLeave() {
  if (!isDirty()) return true;
  const answer = await ask(`Save the changes to ${shown.name || shown.folder}?`, "If you don't save, your changes are lost.", "Save", { other: "Don't Save" });
  if (answer !== "other" && !(answer === "yes" && (await save()))) return false;
  shown = null;
  return true;
}
addEventListener("beforeunload", (event) => isDirty() && event.preventDefault());

// The VM can be started and stopped elsewhere meanwhile.
async function watch() {
  try {
    const { vms } = await call("GET", vm.list);
    const now = vms.find((v) => v.id === vm.id)?.state || null;
    if (shown && state !== now && !saving) {
      const answer = await read();
      state = now;
      if (isDirty()) {
        shown.open = answer.open;
        draw();
        if (inputs.size) update();
      } else if (!document.querySelector("dialog[open]")) take(answer);
    }
    state = now;
  } catch {
    // Said when something is asked for.
  }
  setTimeout(watch, REFRESH_MS);
}

load().then(watch);
