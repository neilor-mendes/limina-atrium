# Atrium

A browser UI for the [limina](https://github.com/liminavm/limina) VMs on a Mac. This first version
lists them and starts, resumes and stops them, from a browser on the same Mac.

It needs Limina.app in `/Applications` (or `--limina <path to the command>`) and Rust to build.

```sh
cargo build --release
target/release/atrium serve --create-key    # makes a key, prints it once, and serves
```

Open <http://localhost:7345> and sign in with the key. Later, `atrium serve` is enough. VMs go on
running when Atrium ends, and those started elsewhere are listed and stopped the same.

## Keys

The server does not start without a key, and nothing about the VMs is answered without one.

```sh
atrium serve --create-key laptop   # make a key called laptop, then serve
atrium key create phone            # make another; a running server takes it at once
atrium key list
atrium key revoke phone            # also signs out the browsers that used it
```

A key is shown when it is made and cannot be shown again: only its hash is kept, in
`~/Library/Application Support/Limina Atrium/keys.toml` (`$ATRIUM_KEYS` overrides it), readable by
you alone. A browser swaps the key for a cookie that lasts 12 hours, or until Atrium ends.

What this does and does not protect:

- The server listens on 127.0.0.1 only, and there is no option to change that: it speaks plain
  HTTP, so on a network the key could be read. That waits for TLS.
- Another user of this Mac, or a web page open in your browser, cannot use it without a key.
- A program running as you can: it can already run `limina` itself.

## API

`Authorization: Bearer <key>`. Errors are `{"error": "…"}`.

| | |
|---|---|
| `GET /api/vms` | the server's name, and its VMs with their state |
| `POST /api/vms/{id}/start` | start or resume; answers once it is up |
| `POST /api/vms/{id}/stop` | body `{}` asks the guest to power off, `{"force": true}` ends it now |

`id` is the UUID in the VM's definition. A POST with a body needs `Content-Type: application/json`.

A VM that needs your agreement to something, such as reaching a new file, is not started: agree in
Limina on the Mac, then start it here.

## How it is built

- `src/limina.rs`: the part of limina that finds VMs and reads their state, carried over because
  limina keeps it in a binary. It names the commit it came from. It only reads.
- `src/control.rs`: starts and stops through the `limina` command, so limina's checks apply.
- `src/keys.rs`, `src/server.rs`: the keys, and the HTTP side.
- `web/`: the page, plain files built into the program.

`cargo test` runs without Limina.app, against a stand-in for its command.

## Next

1. Settings, disks and the serial console.
2. TLS, then several servers in one page.
3. A trial of the VM's screen in the browser, measured before it is built on.

## License

GPL-2.0-only WITH LicenseRef-limina-exception, as limina, whose code is in it. See `LICENSES/`.
