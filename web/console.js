// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
"use strict";

const vm = here();
const RETRY_MS = 2000;

// 80 by 24 is what a guest takes a serial line for: it has no way to be told another size.
const term = new Terminal({ cols: 80, rows: 24, scrollback: 5000, disableStdin: true, fontSize: 14 });
term.open($("screen"));
$("settings").href = vm.page("hardware");
$("to-serial").href = vm.page("hardware", "serial");

const expanded = () => document.body.classList.contains("expanded");
// Nothing but the terminal, for the picture of it in a VM's summary.
const preview = new URLSearchParams(location.search).has("preview");
if (preview) document.body.classList.add("preview");

// The size of text anywhere, or less where there is no room for that. Expanded, as large as there is
// room for. What is taken off is the space around the terminal, its scroll bar.
function fit() {
  const room = $("room").getBoundingClientRect();
  const [beside, above, least, most] = preview ? [20, 0, 3, 14] : expanded() ? [32, 0, 8, 200] : framed ? [32, 0, 8, 14] : [64, 56, 12, 14];
  const fits = (size) => {
    term.options.fontSize = size;
    const text = document.querySelector(".xterm-screen").getBoundingClientRect();
    return text.width <= room.width - beside && text.height <= room.height - above;
  };
  let [low, high] = [least, most];
  while (low < high) {
    const size = Math.ceil((low + high) / 2);
    if (fits(size)) low = size;
    else high = size - 1;
  }
  fits(low);
}
addEventListener("resize", fit);
fit();

// Expanded, the console has the whole page, and its buttons are over its corner only while the
// pointer moves.
let still = null;
function stir() {
  document.body.classList.remove("still");
  clearTimeout(still);
  still = setTimeout(() => document.body.classList.add("still"), 2500);
}
addEventListener("pointermove", stir);
addEventListener("pointerdown", stir);

function expand(on) {
  document.body.classList.toggle("expanded", on);
  // As a tab, it has to come out over the page it is in.
  window.frameElement?.classList.toggle("over-all", on);
  $("expand").textContent = on ? "Collapse" : "Expand";
  fit();
  stir();
  if (on || typing) term.focus();
}
$("expand").onclick = () => expand(!expanded());
// While typing, Escape is the guest's.
addEventListener("keydown", (e) => e.key === "Escape" && expanded() && !typing && !document.querySelector("dialog[open]") && expand(false), true);

const bytes = new TextEncoder();
let socket = null;
let typing = false;
let live = null;
const look = offerStart($("start"), () => live, (why) => why && ($("status").textContent = why));

function send(data) {
  if (typing && socket?.readyState === WebSocket.OPEN) socket.send(data);
}
term.onData((text) => send(bytes.encode(text)));
term.onBinary((text) => send(Uint8Array.from(text, (c) => c.charCodeAt(0))));

function say(status) {
  if (status.name) {
    $("name").textContent = status.name;
    document.title = `${status.name} console – Atrium`;
  }
  const now = !status.live ? "Not running. It goes on here when the VM starts." : status.typing ? "Live. What you type goes to the VM." : "Live, watching only.";
  $("status").textContent = status.note ? (status.live ? `${now} ${status.note}` : `Not attached: ${status.note}`) : now;
  $("typing").disabled = !status.live;
  $("typing").hidden = Boolean(status.watch_only);
  const turned = live !== status.live;
  live = status.live;
  document.body.classList.toggle("live", live);
  if (turned) look();
  $("typing").textContent = status.typing ? "Stop Typing" : "Allow Typing…";
  if (status.clear) term.reset();
  if (status.typing && !typing) term.focus();
  typing = status.typing;
  term.options.disableStdin = !typing;
}

function connect() {
  socket = new WebSocket(`${location.protocol === "https:" ? "wss" : "ws"}://${location.host}${vm.path("console")}`);
  socket.binaryType = "arraybuffer";
  socket.onmessage = ({ data }) => (typeof data === "string" ? say(JSON.parse(data)) : term.write(new Uint8Array(data)));
  socket.onclose = async () => {
    typing = false;
    document.body.classList.remove("live");
    term.options.disableStdin = true;
    $("typing").disabled = true;
    $("typing").textContent = "Allow Typing…";
    // A WebSocket does not say why it was refused; the list does.
    const answer = await fetch(vm.list).catch(() => null);
    if (answer?.status === 401) {
      const link = document.createElement("a");
      link.href = "/";
      link.textContent = "Sign in";
      $("status").replaceChildren("Signed out. ", link, " and reload this page.");
      return;
    }
    if (await onlyWatched(answer)) return void ($("status").textContent = ONLY_WATCHED);
    const said = answer && !answer.ok ? (await answer.json().catch(() => ({}))).error : null;
    $("status").textContent = `${said || "The server does not answer."} Trying again…`;
    setTimeout(() => {
      term.reset();
      connect();
    }, RETRY_MS);
  };
}

const ABOUT = "What you type goes straight to the guest, and a guest in trouble may offer a root shell here. While this is on, other programs you run on the Mac can type into it too. It is turned off when you close this page.";
$("typing").onclick = async () => {
  if (typing) return socket.send("watch");
  const yes = await ask("Type into this VM's console?", ABOUT, "Allow Typing");
  if (yes && socket.readyState === WebSocket.OPEN) socket.send("type");
};

connect();
