// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
"use strict";

const $ = (id) => document.getElementById(id);
const query = new URLSearchParams(location.search);
const server = query.get("server");
const base = server ? `/api/servers/${encodeURIComponent(server)}/vms` : "/api/vms";
const path = `${base}/${encodeURIComponent(query.get("vm") || "")}/screen`;
const RETRY_MS = 2000;
const glass = $("glass");

// Where a key sits, in the browser's words and in Linux's. The guest decides what it types.
const KEYS = {
  Escape: "ESC", Minus: "MINUS", Equal: "EQUAL", Backspace: "BACKSPACE", Tab: "TAB", BracketLeft: "LEFTBRACE", BracketRight: "RIGHTBRACE",
  Enter: "ENTER", ControlLeft: "LEFTCTRL", ControlRight: "RIGHTCTRL", Semicolon: "SEMICOLON", Quote: "APOSTROPHE", Backquote: "GRAVE",
  ShiftLeft: "LEFTSHIFT", ShiftRight: "RIGHTSHIFT", Backslash: "BACKSLASH", Comma: "COMMA", Period: "DOT", Slash: "SLASH", Space: "SPACE",
  AltLeft: "LEFTALT", AltRight: "RIGHTALT", MetaLeft: "LEFTMETA", MetaRight: "RIGHTMETA", CapsLock: "CAPSLOCK", IntlBackslash: "102ND", IntlRo: "RO",
  ArrowUp: "UP", ArrowDown: "DOWN", ArrowLeft: "LEFT", ArrowRight: "RIGHT", Home: "HOME", End: "END", PageUp: "PAGEUP", PageDown: "PAGEDOWN",
  Insert: "INSERT", Delete: "DELETE", NumpadEnter: "KPENTER", NumpadAdd: "KPPLUS", NumpadSubtract: "KPMINUS", NumpadMultiply: "KPASTERISK",
  NumpadDivide: "KPSLASH", NumpadDecimal: "KPDOT",
};
function keyOf(code) {
  const plain = /^(?:Key([A-Z])|Digit([0-9])|(F[0-9]{1,2}))$/.exec(code);
  const pad = /^Numpad([0-9])$/.exec(code);
  const name = plain ? plain[1] || plain[2] || plain[3] : pad ? `KP${pad[1]}` : KEYS[code];
  return name && `KEY_${name}`;
}

let socket = null;
let control = false;
const held = new Map();

function send(what) {
  if (socket?.readyState === WebSocket.OPEN) socket.send(JSON.stringify(what));
}

function press(what, name, down) {
  const key = `${what} ${name}`;
  if (down ? held.has(key) : !held.has(key)) return;
  down ? held.set(key, [what, name]) : held.delete(key);
  send({ [what]: [name, down] });
}

// A key whose release goes to another window would stay down in the guest.
function letGo() {
  for (const [what, name] of [...held.values()]) press(what, name, false);
}

let place = null;
function move(event) {
  const at = glass.getBoundingClientRect();
  const first = !place;
  place = [(event.clientX - at.left) / at.width, (event.clientY - at.top) / at.height];
  if (first) requestAnimationFrame(moved);
}
function moved() {
  if (place) send({ at: place });
  place = null;
}

const BUTTONS = ["left", "middle", "right"];
glass.onpointermove = (event) => control && move(event);
glass.onpointerdown = (event) => {
  if (!control || !BUTTONS[event.button]) return;
  glass.setPointerCapture(event.pointerId);
  move(event);
  moved();
  press("button", BUTTONS[event.button], true);
};
glass.onpointerup = (event) => {
  if (!control || !BUTTONS[event.button]) return;
  move(event);
  moved();
  press("button", BUTTONS[event.button], false);
};
glass.onpointercancel = letGo;
glass.oncontextmenu = (event) => control && event.preventDefault();
glass.addEventListener("wheel", (event) => {
  if (!control) return;
  event.preventDefault();
  const per = event.deltaMode === WheelEvent.DOM_DELTA_PIXEL ? 100 : 3;
  send({ scroll: [-event.deltaY / per, event.deltaX / per] });
}, { passive: false });

function key(event, down) {
  const name = keyOf(event.code);
  if (!control || !name) return;
  event.preventDefault();
  press("key", name, down);
  // macOS does not tell of a key let go while Command is down.
  if (!down && event.key === "Meta") letGo();
}
glass.onkeydown = (event) => key(event, true);
glass.onkeyup = (event) => key(event, false);
glass.onblur = letGo;

function say(status) {
  if (status.name) {
    $("name").textContent = status.name;
    document.title = `${status.name} screen – Atrium`;
  }
  const now = !status.live ? "Not running. It goes on here when the VM starts." : status.control ? "Live. Your keyboard and mouse go to the VM while its screen is selected." : "Live, watching only.";
  $("status").textContent = status.note ? (status.live ? `${now} ${status.note}` : status.note) : now;
  $("control").disabled = !status.live;
  $("control").textContent = status.control ? "Only Watch" : "Use Keyboard and Mouse…";
  if (!status.control) held.clear();
  if (status.control && !control) glass.focus({ preventScroll: true });
  control = status.control;
}

async function draw(png) {
  try {
    const picture = await createImageBitmap(new Blob([png], { type: "image/png" }));
    if (glass.width !== picture.width || glass.height !== picture.height) {
      glass.width = picture.width;
      glass.height = picture.height;
    }
    glass.getContext("2d").drawImage(picture, 0, 0);
    picture.close();
  } finally {
    send("drawn");
  }
}

function connect() {
  socket = new WebSocket(`${location.protocol === "https:" ? "wss" : "ws"}://${location.host}${path}`);
  socket.binaryType = "arraybuffer";
  socket.onmessage = ({ data }) => (typeof data === "string" ? say(JSON.parse(data)) : draw(data));
  socket.onclose = async () => {
    say({ live: false, control: false });
    const answer = await fetch(base).catch(() => null);
    if (answer?.status === 401) {
      const link = document.createElement("a");
      link.href = "/";
      link.textContent = "Sign in";
      $("status").replaceChildren("Signed out. ", link, " and reload this page.");
      return;
    }
    $("status").textContent = "The server does not answer. Trying again…";
    setTimeout(connect, RETRY_MS);
  };
}

$("control").onclick = () => (control ? send({ control: false }) : $("ask").showModal());
$("ask").addEventListener("close", () => {
  if ($("ask").returnValue === "yes") send({ control: true });
  $("ask").returnValue = "";
});

connect();
