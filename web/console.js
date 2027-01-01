// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
"use strict";

const $ = (id) => document.getElementById(id);
const query = new URLSearchParams(location.search);
const server = query.get("server");
const base = server ? `/api/servers/${encodeURIComponent(server)}/vms` : "/api/vms";
const path = `${base}/${encodeURIComponent(query.get("vm") || "")}/console`;
const RETRY_MS = 2000;

// 80 by 24 is what a guest takes a serial line for: it has no way to be told another size.
const term = new Terminal({ cols: 80, rows: 24, scrollback: 5000, disableStdin: true, fontSize: 14 });
term.open($("screen"));

const bytes = new TextEncoder();
let socket = null;
let typing = false;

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
  $("typing").textContent = status.typing ? "Stop Typing" : "Allow Typing…";
  if (status.clear) term.reset();
  if (status.typing && !typing) term.focus();
  typing = status.typing;
  term.options.disableStdin = !typing;
}

function connect() {
  socket = new WebSocket(`${location.protocol === "https:" ? "wss" : "ws"}://${location.host}${path}`);
  socket.binaryType = "arraybuffer";
  socket.onmessage = ({ data }) => (typeof data === "string" ? say(JSON.parse(data)) : term.write(new Uint8Array(data)));
  socket.onclose = async () => {
    typing = false;
    term.options.disableStdin = true;
    $("typing").disabled = true;
    $("typing").textContent = "Allow Typing…";
    // A WebSocket does not say why it was refused; the list does.
    const answer = await fetch(base).catch(() => null);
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

$("typing").onclick = () => (typing ? socket.send("watch") : $("ask").showModal());
$("ask").addEventListener("close", () => {
  if ($("ask").returnValue === "yes" && socket.readyState === WebSocket.OPEN) socket.send("type");
  $("ask").returnValue = "";
});

connect();
