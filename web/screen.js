// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
"use strict";

const vm = here();
const RETRY_MS = 2000;
const glass = $("glass");
$("settings").href = vm.page("hardware", "display");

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
let clipboard = false;
let live = null;
const look = offerStart($("start"), () => live, (why) => ($("off-error").textContent = why));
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

// Expanded, the picture is as large as there is room for; else it is never larger than it is.
function fit() {
  const scale = expanded() && glass.width ? Math.min(innerWidth / glass.width, innerHeight / glass.height) : 0;
  glass.style.width = scale ? `${glass.width * scale}px` : "";
  glass.style.height = scale ? `${glass.height * scale}px` : "";
}
addEventListener("resize", fit);
// What is at the top of the guest's screen has to be within reach while the mouse is the guest's, so
// the bar then comes only to a pointer at the very edge, and stays while it is on it.
const EDGE = 3;
expander($("expand"), () => control, () => {
  fit();
  if (control) glass.focus({ preventScroll: true });
}, (event) => control && !event.target.closest(".bar") && (event.clientY > EDGE || event.buttons > 0));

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

// The guest's clipboard is given this browser's before the guest is told to paste: with Command-V on a
// Mac, as Ctrl-V, and elsewhere with Ctrl-V. Both take Shift along, which terminals want.
const MAC = /^Mac/.test(navigator.platform);
const SETTLE_MS = 150;
let pasting = null;
let shifted = false;
const pastes = (event) => clipboard && event.code === "KeyV" && !event.altKey && (MAC ? event.metaKey && !event.ctrlKey : event.ctrlKey && !event.metaKey);
// With nothing to paste the browser may tell of no paste: the keys then go as they are.
function paste() {
  clearTimeout(pasting);
  pasting = null;
  if (!control) return;
  // The keys that were down with V, which may be up by now.
  const isDown = (name) => held.has(`key KEY_LEFT${name}`) || held.has(`key KEY_RIGHT${name}`);
  const ours = (shifted ? ["CTRL", "SHIFT"] : ["CTRL"]).filter((name) => !isDown(name));
  // Down before Command is up: Command alone, pressed and let go, opens something in many guests.
  for (const name of ours) press("key", `KEY_LEFT${name}`, true);
  for (const meta of ["KEY_LEFTMETA", "KEY_RIGHTMETA"]) press("key", meta, false);
  press("key", "KEY_V", true);
  press("key", "KEY_V", false);
  for (const name of ours) press("key", `KEY_LEFT${name}`, false);
}
addEventListener("paste", (event) => {
  if (!clipboard || document.activeElement !== glass) return;
  event.preventDefault();
  const text = event.clipboardData.getData("text/plain");
  if (text) send({ paste: text });
  clearTimeout(pasting);
  pasting = setTimeout(paste, text ? SETTLE_MS : 0);
});

// Some browsers let a page write to the clipboard only on a click.
let copied = "";
async function keep(text) {
  copied = text;
  $("copied").hidden = await navigator.clipboard.writeText(text).then(() => true, () => false);
}
$("copied").onclick = () => keep(copied);

function key(event, down) {
  const name = keyOf(event.code);
  if (!control || !name) return;
  if (down && pastes(event)) {
    if (event.repeat) return;
    shifted = event.shiftKey;
    pasting = setTimeout(paste, SETTLE_MS);
    return;
  }
  event.preventDefault();
  press("key", name, down);
  // macOS does not tell of a key let go while Command is down.
  if (!down && event.key === "Meta") letGo();
}
glass.onkeydown = (event) => key(event, true);
glass.onkeyup = (event) => key(event, false);
glass.onblur = letGo;

function say(status) {
  if (status.copied) return keep(status.copied);
  if (status.name) {
    $("name").textContent = status.name;
    document.title = `${status.name} screen – Atrium`;
  }
  glass.hidden = !status.live;
  $("off").hidden = status.live;
  if (!status.live) {
    $("off-title").textContent = status.dark ? "The VM's screen is off" : status.note ? "There is nothing to show" : "This VM is not running";
    $("off-text").textContent = status.dark ? "The VM is running. Desktops turn the screen off after some minutes without use, and it is off while a VM starts." : status.note || "Its screen appears here when it starts.";
  }
  $("wake").hidden = !status.dark || Boolean(status.watch_only);
  const turned = live !== status.live;
  live = status.live;
  document.body.classList.toggle("live", live);
  if (turned) look();
  const now = !status.live ? (status.dark ? "Running, with its screen off" : status.up ? "Running" : "Not running") : status.control ? "Live. Your keyboard and mouse go to the VM while its screen is selected." : "Live, watching only.";
  $("status").textContent = status.note && status.live ? `${now} ${status.note}` : now;
  $("control").disabled = !status.live;
  $("control").hidden = Boolean(status.watch_only);
  $("control").textContent = status.control ? "Only Watch" : "Use Keyboard and Mouse…";
  if (!status.control) held.clear();
  if (status.control && !control) glass.focus({ preventScroll: true });
  control = status.control;
  clipboard = Boolean(status.clipboard);
  if (!clipboard) $("copied").hidden = true;
}

// Pictures and frames are decoded at their own pace: one that is late is not drawn over a later one.
let came = 0;
let drew = 0;
function put(picture, width, height, number) {
  if (number > drew) {
    drew = number;
    if (glass.width !== width || glass.height !== height) {
      glass.width = width;
      glass.height = height;
      fit();
    }
    glass.getContext("2d").drawImage(picture, 0, 0);
  }
  picture.close();
}

async function draw(png) {
  const number = ++came;
  try {
    const picture = await createImageBitmap(new Blob([png], { type: "image/png" }));
    put(picture, picture.width, picture.height, number);
  } finally {
    send("drawn");
  }
}

// A browser has this only on a page it trusts: one of this Mac, or over HTTPS.
const H264 = (profile) => ({ codec: `avc1.${profile}`, optimizeForLatency: true });
const plays = (async () => Boolean(window.VideoDecoder && (await VideoDecoder.isConfigSupported(H264("640032"))).supported))().catch(() => false);
let decoder = null;
let profile = "";
// The numbers of the frames that are being decoded.
let waiting = [];

function forget() {
  if (decoder && decoder.state !== "closed") decoder.close();
  decoder = null;
  profile = "";
  const lost = waiting.length;
  waiting = [];
  return lost;
}
function restart() {
  for (let lost = forget(); lost > 0; lost--) send("drawn");
  send("restart");
}

function play(frame, begins) {
  const number = ++came;
  if (begins) {
    // The profile and level are what follows the first start code and the kind of what it starts.
    const now = [...frame.subarray(5, 8)].map((b) => b.toString(16).padStart(2, "0")).join("");
    if (!decoder || profile !== now) {
      for (let lost = forget(); lost > 0; lost--) send("drawn");
      const mine = (decoder = new VideoDecoder({
        output: (picture) => {
          if (decoder !== mine) return picture.close();
          put(picture, picture.displayWidth, picture.displayHeight, waiting.shift());
          send("drawn");
        },
        error: () => decoder === mine && restart(),
      }));
      decoder.configure(H264((profile = now)));
    }
  } else if (!decoder) return send("drawn");
  waiting.push(number);
  try {
    decoder.decode(new EncodedVideoChunk({ type: begins ? "key" : "delta", timestamp: number, data: frame }));
  } catch {
    restart();
  }
}

// A byte naming its kind, and the thing; or, from limina's debugging aid, a PNG as it is.
function show(data) {
  const bytes = new Uint8Array(data);
  const kind = String.fromCharCode(bytes[0]);
  if (kind === "k" || kind === "d") play(bytes.subarray(1), kind === "k");
  else draw(kind === "p" ? bytes.subarray(1) : bytes);
}

function connect() {
  socket = new WebSocket(`${location.protocol === "https:" ? "wss" : "ws"}://${location.host}${vm.path("screen")}`);
  socket.binaryType = "arraybuffer";
  socket.onopen = async () => (await plays) && send("video");
  socket.onmessage = ({ data }) => (typeof data === "string" ? say(JSON.parse(data)) : show(data));
  socket.onclose = async () => {
    forget();
    say({ live: false, control: false, note: "The server does not answer." });
    const answer = await fetch(vm.list).catch(() => null);
    if (answer?.status === 401) {
      const link = element("a", "", "Sign in");
      link.href = "/";
      $("off-title").textContent = "You are signed out";
      $("off-text").replaceChildren(link, " and reload this page.");
      $("status").textContent = "";
      return;
    }
    if (await onlyWatched(answer)) {
      say({ live: false, control: false, note: ONLY_WATCHED });
      return void ($("status").textContent = "");
    }
    $("status").textContent = "Trying again…";
    setTimeout(connect, RETRY_MS);
  };
}

$("wake").onclick = () => send("wake");

const ABOUT = "What you type, click and paste here goes to the guest, also while someone uses it at the Mac, and text that is copied in the guest goes to your clipboard. While this is on, other programs you run on the Mac can do the same. It is turned off when you close this page.";
$("control").onclick = async () => {
  if (control) return send({ control: false });
  if (await ask("Use this VM's keyboard and mouse?", ABOUT, "Use Them")) send({ control: true });
};

connect();
