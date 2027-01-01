// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
"use strict";

const vm = here();
const RETRY_MS = 2000;

// 80 by 24 is what a guest takes a serial line for: it has no way to be told another size.
const term = new Terminal({ cols: 80, rows: 24, scrollback: 5000, disableStdin: true, fontSize: 14 });
term.open($("screen"));
$("settings").href = $("to-serial").href = vm.page("settings");
$("to-serial").hash = "display";

// As large as there is room for, within reason.
function fit() {
  const room = $("room").getBoundingClientRect();
  term.options.fontSize = Math.max(12, Math.min(20, Math.floor((room.width - 64) / 80 / 0.61), Math.floor((room.height - 88) / 24 / 1.2)));
}
addEventListener("resize", fit);
fit();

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
  const turned = live !== status.live;
  live = status.live;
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
