<img src="web/icon.svg" alt="" width="96">

# Atrium

A browser UI for the [limina](https://github.com/liminavm/limina) VMs on one Mac or several. From a
browser, on the same Mac or another machine, it can:

- make VMs, from Debian, Ubuntu or Fedora images, an ISO, or another VM, and delete them
- start, stop and suspend them, by hand, at login or at [set hours](#running-hours)
- show their [screen as live video](#screen-a-trial), with the clipboard, and their
  [serial console](#serial-console)
- change their [hardware](#settings-and-drives): disks, CD-ROMs, network cards, ports and shared folders
- keep [snapshots](#snapshots) and [backups](#backups), and copy or move VMs to another Mac
- give each person a [key with a role](#keys), keep a [log](#log), and [notify](#alerts) of trouble

[From a shell](#from-a-shell), `atrium vm` does much of the same for scripts.

It needs Limina.app in `/Applications` (or `--limina <path to the command>`) and Rust to build. Some
of it needs a limina newer than its releases: live video and the clipboard, several network cards,
forwarded ports, a display without a window, and growing a guest's file system. With an older one the
rest still works, and the screen is shown as pictures.

```sh
cargo build --release
target/release/atrium serve --create-key    # makes a key, prints it once, and serves
```

Open <http://localhost:7345> and sign in with the key. Later, `atrium serve` is enough. VMs go on
running when Atrium ends, and those started elsewhere are listed and stopped the same.

To update it, build it again and restart it. If it [starts at login](#at-login), that is:

```sh
cargo build --release
launchctl kickstart -k gui/$(id -u)/app.limina.atrium
```

## Keys

The server does not start without a key, and nothing about the VMs is answered without one.

```sh
atrium serve --create-key laptop   # make a key called laptop, then serve
atrium key create phone            # make another; a running server takes it at once
atrium key create tv --role viewer # one that may only look
atrium key role phone operator     # another role; its browsers sign in again
atrium key list
atrium key revoke phone            # also signs out the browsers that used it
```

A key is shown when it is made and cannot be shown again: only its hash is kept, in
`~/Library/Application Support/Limina Atrium/keys.toml` (`$ATRIUM_KEYS` overrides it), readable by
you alone. A browser swaps the key for a cookie that lasts 12 hours, or until Atrium ends.

Each key has a role:

| | |
|---|---|
| viewer | sees every VM, its settings, its console and its screen, and changes nothing |
| operator | also starts, stops and suspends VMs, takes snapshots of them, makes a backup that is set up, and types and clicks in them |
| administrator | also makes, changes and deletes VMs, agrees to what one reaches on its Mac, and manages servers and keys |

One made in a terminal is an administrator's unless told otherwise, as are those from before there
were roles. An administrator also manages them in the page: **Keys** is in the menu at their name, at
the top right. The last administrator's key cannot be taken away. Give people the least that does: a
console can show what the guest prints, and an operator who types in one may have a root shell there.

What this does and does not protect:

- Unless told to serve a network (below), the server is reached from this Mac only.
- After five wrong keys, whoever sends them has to wait between tries, up to a minute.
- Another user of this Mac, or a web page open in your browser, cannot use it without a key.
- A program running as you can: it can already run `limina` itself.

## At login

```sh
atrium login on --images ~/ISOs    # now and at each login, with the options of `atrium serve`
atrium login status
atrium login off                   # also ends it; VMs go on running
```

macOS then starts Atrium when you log in, and again if it fails. To change its options, run
`atrium login on` with the new ones. It runs the `atrium` you ran that with, so leave that where it
is; after building it again, run `atrium login on` once more. End an Atrium in a terminal first.
What it says is in `~/Library/Logs/app.limina.atrium.log`. macOS may ask whether it may read a folder
such as Downloads. An address for `--listen` that is not there yet, as a VPN's, is waited for.

**Start at login**, in a VM's Options, starts that VM with it, or resumes it. That is done once for
each login, so a VM you stop stays stopped. One that needs your agreement is not started, and Recent
tasks says so. A Mac nobody logs in to starts neither: turn on automatic login if it has to.

## From other machines

```sh
atrium serve --listen 192.168.1.20    # this Mac's address on the network; can be repeated
atrium fingerprint                    # the certificate's, to compare
```

Then open `https://192.168.1.20:7345`. On the network everything is encrypted, with a certificate
Atrium makes for itself the first time and keeps in `identity.pem` beside the keys. A browser does
not know it, so it warns once: look at the certificate there, compare its SHA-256 fingerprint with
the one `atrium serve` printed, and go on only if they are the same. This Mac keeps using
<http://localhost:7345>.

An address a router hands out can change, and Atrium then has to be started again with the new one;
most routers can reserve one. macOS may ask whether Atrium may accept connections.

**From outside your network, use a VPN** such as Tailscale or WireGuard, and give `--listen` this
Mac's address on it. Don't forward a port on the router to Atrium: whoever gets hold of a key, or
of a fault in Atrium, would have your VMs, and a root shell in them through the console.

## Several servers on one page

Open Atrium on the Mac you use and choose **Add Server…**, with the address of another Mac's Atrium
(started with `--listen`) and a key made there for this one:

```sh
atrium key create my-laptop     # on the other Mac
atrium fingerprint              # there too, to compare with what the page shows
```

The browser talks only to the Atrium it opened, which passes requests on. It knows each server by
the fingerprint you compared, and does not send the key to one that shows another.

- The other servers' keys are in this Mac's login keychain, and never go to the browser. macOS may
  ask whether Atrium may read them, above all after it was built again.
- Whoever can sign in to this Atrium can use every server added to it, as far as their role goes, and
  no further than the role of the key the server was added with. One whose Atrium is from before
  roles does not show its consoles to a viewer, since it could not keep them from typing.
- The list is in `servers.toml` beside the keys. Servers added to another Atrium are not shown.

## From a shell

`atrium vm` asks an Atrium that runs, as a browser does: what it does is in the log under its key's
name, and within that key's role. Make it a key of its own:

```sh
export ATRIUM_KEY=$(atrium key create scripts --role operator)

atrium vm list
atrium vm start web
atrium vm snapshot web "before the upgrade"
atrium vm stop web --wait 60 || atrium vm stop web --force
atrium vm list --json | jq -r '.[] | select(.state == "running") | .name'
```

There are also `show`, `suspend`, `clone`, `snapshots` and `backup`; `atrium vm --help` has them all.
A VM is named by its name or its id. What fails says why on the standard error, and ends with a
status that is not 0. `--json` prints what the API answers.

`atrium api` asks anything else of what is listed below:

```sh
atrium api GET /api/vms/storage
atrium api POST /api/vms/$id/labels '{"folder": "Work", "tags": ["web"]}'
```

It asks `http://localhost:7345`. Another Mac is named with `--url https://192.168.1.20:7345` and with
`--fingerprint`, which `atrium fingerprint` says there, or with `ATRIUM_URL` and `ATRIUM_FINGERPRINT`.
A server that was added to the one that is asked is `--on` and its name. A VM that asks for an
agreement is not started from here: agree to it in the browser.

## API

`Authorization: Bearer <key>`. Errors are `{"error": "…"}`.

| | |
|---|---|
| `GET /api/vms` | the server's name, and its VMs with their state |
| `GET /api/vms/new` | what a new VM can have: the ISOs offered, and the Mac's size |
| `POST /api/vms/new` | make a VM; answers it, stopped. With a `cloud` installer it answers 202 and `making` |
| `GET /api/vms/new/{making}` | how that is going: `doing`, and then the VM's `id` or the `error` |
| `POST /api/vms/{id}/clone` | body `{"name": "two", "cdroms": false}` makes another like it; answers once it is made, with its `id`, or after 5 s without one |
| `GET /api/vms/{id}/clone` | how its last clone is going: made once there is an `id`, failed if there is an `error` |
| `POST /api/transfers` | body `{"from": null, "vm": "…", "to": "…", "name": "two", "cdroms": false, "move": false}` copies or moves a VM from one server to another, each by its id here or `null` for this one; answers 202 and the `task` |
| `POST /api/transfers/{task}/cancel` | give that up |
| `/api/vms/transfer/…` | what one Atrium asks of another to do that: see `src/transfer.rs` |
| `POST /api/vms/{id}/delete` | move a stopped VM to the Trash |
| `POST /api/vms/{id}/start` | start or resume; answers once it is up |
| `POST /api/vms/{id}/agree` | body `{"agree": "…"}` starts it and agrees to what a refused start said: see below |
| `POST /api/vms/{id}/stop` | body `{}` asks the guest to power off, `{"force": true}` ends it now |
| `POST /api/vms/{id}/agent` | have limina put its own agent in the place of the running guest's |
| `POST /api/vms/{id}/guest-disk` | body `{"mount": "/"}` has the running guest give that file system the space beside it |
| `GET /api/vms/{id}/agent` | the command that installs it over SSH, for a guest without one |
| `POST /api/vms/{id}/suspend` | write its session to the disk; answers once that is under way |
| `GET`, `POST /api/vms/{id}/login` | body `{"on": true}` starts it at login; `atrium` says whether Atrium is |
| `GET`, `POST /api/vms/{id}/hours` | body `{"hours": {"days": [1, 2], "start": "08:00", "stop": "18:00"}}` starts it and shuts it down then; 0 is Sunday, `start` or `stop` can be left out, and `null` for `hours` ends it |
| `GET`, `POST /api/vms/alerts` | what the Mac notifies of: `{"backups": true, "runs": true, "space": true}` |
| `POST /api/vms/alerts/test` | show a notification there now |
| `GET`, `POST /api/vms/{id}/snapshots` | its snapshots, newest first; body `{"name": "before the upgrade"}` takes one |
| `POST /api/vms/{id}/snapshots/{snapshot}/restore` | go back to one; answers the snapshot of how the VM was until then |
| `POST /api/vms/{id}/snapshots/{snapshot}/delete` | delete one |
| `POST /api/vms/{id}/labels` | body `{"folder": "Work", "tags": ["web"]}`; an empty folder is none |
| `POST /api/vms/{id}/template` | body `{"on": true}` makes it a template, which is not started |
| `GET /api/vms/{id}/backups` | its schedule, its backups, newest first, and what one being made is at |
| `POST /api/vms/{id}/backups/schedule` | body `{"weekday": 6, "hour": 2, "minute": 0, "keep": 7, "folder": "/Volumes/Backup", "shut_down": true}`; 0 is Sunday, and without `weekday` it is every day |
| `POST /api/vms/{id}/backups/end` | schedule no more; those there are stay |
| `POST /api/vms/images` | body `{"name": "debian.iso", "size": 123456789}` begins an upload; answers `uploading`, a token, and `piece`, a size |
| `PUT /api/vms/images/{token}/pieces/{n}` | the bytes of each piece of that size, in order from 0; the last has the rest |
| `POST /api/vms/images/{token}/end` | body `{"done": true}` keeps it, `false` gives it up; `GET /api/vms/images/{token}` says how it goes |
| `POST /api/vms/images/delete` | body `{"name": "debian.iso"}`, one that was uploaded |
| `GET`, `POST /api/vms/{id}/backups/now` | body `{"shut_down": true}` makes one; `GET` says how that is going, or went |
| `POST /api/vms/{id}/backups/{backup}/restore`, `…/delete` | as of a snapshot |
| `GET`, `POST /api/vms/{id}/backups/{backup}/vm` | body `{"name": "web-restored"}` makes another VM of it; `GET` says how that is going, or went |
| `GET /api/vms/{id}/usage/{hour or day}` | what it used: `[start of the step, MiB held, thousandths of the Mac's CPU]` |
| `GET /api/vms/storage` | the disk's size and room, and what each VM, its snapshots, its backups and the downloaded images take, in bytes |
| `POST /api/vms/storage/forget-images` | delete the downloaded images |
| `GET /api/vms/usage/{hour or day}` | the same of all the VMs together |
| `GET /api/tasks/{revision}` | the last 200 things asked, newest first; `null` if nothing changed since that revision |
| `GET /api/log?find=…&before=…` | the log, newest first, 100 at a time: those older than the id `before` |
| `GET /api/log.csv?find=…` | all of it as a file |
| `GET /api/vms/{id}/settings` | its settings and drives, and the `revision` they were read at |
| `POST /api/vms/{id}/settings` | save a change; answers the settings after it |
| `POST /api/vms/{id}/forwards` | body `{"forwards": [{"host": 8080, "guest": 80}]}` has these ports of the Mac lead to the guest's, and no others; also of a running VM |
| `GET /api/vms/{id}/console` | a WebSocket with the VM's serial line: see below |
| `GET /api/vms/{id}/screen` | a WebSocket with its screen, as video or pictures; a trial, and it will change |
| `GET /api/me` | the name and role of the key this is asked with |
| `GET`, `POST /api/keys` | the keys; body `{"name": "tv", "role": "viewer"}` makes one and answers it |
| `POST /api/keys/role`, `POST /api/keys/revoke` | body with the `name`, and the new `role` |
| `GET`, `POST /api/servers`, `DELETE /api/servers/{id}` | the servers added to this one |
| `POST /api/servers/look` | the fingerprint an `address` shows, without sending a key |
| `/api/servers/{id}/vms…` | as `/api/vms…`, on that server |

A server that cannot be used answers 502, with why. What the key's role does not allow answers 403.
A request can ask to be allowed less than its key is, with the header `Atrium-Role: viewer`.

A change names the `revision` it was made to, and is refused with 409 if the VM's definition is
another by then. It has only what is to change, and is made as a whole or not at all, but for a
disk that had grown before something failed, which the error names:

```json
{"revision": "…", "change": {
  "name": "Box", "colour": "teal", "cpus": 4, "cpu_reclaim": "light", "memory": "8G", "reclaim": "moderate",
  "ipa_granule": "4k", "serial_console": "both", "window": false, "screen": true, "resolution": "1920x1080",
  "notch": "avoid", "edge_hold": "standard", "metal_transport": false,
  "network": {"mode": "bridged", "uplink": "en0"}, "ssh_port": 0, "tpm": true, "reset_tpm": false,
  "machine": "acpi", "nested_virt": false, "snd_short_steps": true,
  "drives": [{"kind": "attach-cdrom", "path": "/Users/me/debian.iso"},
             {"kind": "disk", "index": 0, "size": "64G"}, {"kind": "new-disk", "size": "32G"},
             {"kind": "attach-disk", "path": "/Users/me/data.raw"}, {"kind": "cdrom", "index": 0}],
  "shares": [{"name": "Projects", "path": "/Users/me/Projects", "read_only": true}]}}
```

`shares` is every folder of the Mac the VM is to have.

`drives` is every drive the VM is to have, in the order it tries them at start. One it has and the
list does not name is detached. `index` counts among the disks, or the CD-ROMs, as they were shown.

A new VM, whose `installer` is one of the ISOs offered, `{"path": "/Users/me/debian.iso"}`, or null:

```json
{"name": "Box", "cpus": 2, "memory": "2G", "disk": "32G", "window": false, "installer": {"image": "debian.iso"}}
```

`id` is the UUID in the VM's definition. A POST with a body needs `Content-Type: application/json`.

A VM that reaches something new on its Mac, such as a file outside its own folder or a bridged
network, is not started until someone agrees. The refusal has what it asks in `asks`, and an `agree`
to send back to agree to exactly that: if the VM asks for anything else by then, or its definition
changed, it is refused again with the new list. The page shows the list and asks. So an
administrator's key can give a VM any file its Mac's user can read: keep those few.

## Making VMs

**New VM…** makes one that starts with a system on it, or with a blank disk and an ISO to install
from.

The systems are Debian 13, Ubuntu 26.04 LTS and Fedora 45: the distributions' own cloud images, with
no desktop. Give a user, an SSH key or a password or both, and any packages; the VM sets them up when
it first starts, and takes its name as its host name. The user has sudo without a password. The
password is for the Console, and SSH takes only the key. The VM keeps what it was told, with a hash of
the password, on a small disc in its folder, `setup.iso`, which can be detached in Hardware after the
first start.

Such a VM has limina's agent from its first start, which tells its disks and addresses and lets
Atrium shut it down in order. It is on that disc too, if the limina here comes with one.

An image is downloaded over HTTPS when it is first asked for, checked against the checksum the
distribution has beside it, and kept in `~/Library/Caches/Limina Atrium` (or `$ATRIUM_CACHE`), one of
each, for the next VM. These take 1 to 3 GB each and can be deleted at any time. Recent tasks shows
how a download goes; closing the page does not end it, and ending Atrium does.

With an ISO and no window the
installation runs on the serial console, which Debian's installer can do; one with only a graphical
installer needs **Window** on, and someone at the Mac.

**Upload ISO…**, in a server's **Installer images**, sends one from the computer the browser is on to
that server, also to another Mac. It goes on while the page is open, and is kept in `images`, beside
the keys, until it is deleted there. A new VM can be made with it, and an existing one have it as a
CD-ROM.

Before a VM first starts with a file from outside its folder, an administrator has to agree to it,
here or on the Mac. An uploaded ISO a VM is made with needs no asking. For a folder of others that
need none, name it when starting Atrium:

```sh
atrium serve --images ~/ISOs
```

The ISOs in it are offered by name, and limina does not ask about a VM made with one: whoever holds
a key may use everything in that folder, so keep only installers there.

A running VM's Summary has what limina's agent in it says: how full the guest's disks are, its
addresses and its kernel. **Update Agent** is there when limina has another build of the agent than
the guest: the guest tries the new one out before it takes the old one's place. For a guest without
an agent, or with one from before it could be updated, **Install Agent…** shows a command to run in
Terminal on that Mac. It takes a limina with `limina agent`.

**Clone…**, in Actions or with the right button on a VM, makes another VM like a stopped one. It has
a copy of every disk the VM writes to, those outside its folder too; on the library's own volume
that is instant and takes no room until either VM writes. Its id and MAC address are made anew, a VM
with a pinned SSH port gives its clone the next free one, and passkeys and forwarded ports are not
copied. Its TPM is,
since an encrypted guest may not start without it: reset it in Hardware if it need not be. limina
lets a clone start as it does any VM made on the Mac, so one nobody has agreed to start there is not
cloned, nor a disk outside its folder nobody agreed to. What it only reads, as shared folders and
read-only disks, it uses where it is, and limina asks on the Mac before its first start with that.

With another **Server** chosen there, the VM is copied to that Mac, or moved: then the original goes
to the Trash once the other is in the library there. The key of this Atrium for that server has to be
an administrator's. All its files are copied, also those it only reads, as nothing of the one Mac is
on the other; so each file outside its folder has to have been agreed to. Shared folders are left
out, and snapshots and backups stay. A moved VM keeps its MAC address, and limina gives it a new id.
It has to be stopped. Where the library is on APFS, a VM that is copied can start again as soon as
the copying has begun.

The Atrium whose page is used carries the VM from the one server to the other, and has to run until
that is over. It sends 2 MiB at a time, over the same pinned TLS connection as everything else, and
leaves holes out. When a connection breaks it goes on from there, for up to 10 minutes. After that,
or with **Cancel** in Recent tasks, what was copied is deleted and the original stays as it is.

## Folders, tags and templates

**Folder and Tags…**, in a VM's menu, sorts it: the side panel shows its folder, the search there finds
folders and tags as well as names, and a list of VMs can be narrowed to those with a tag. No file is
moved, and limina knows nothing of it.

**Make a Template…** is for a VM that others are to be made from. Atrium does not start it, by hand or
at login, so that it stays as it is, and **New VM from This…** clones it. What is in a template is in
every VM made from it: take out of it first what each should have of its own, as SSH host keys and
`/etc/machine-id`. Limina's own app still starts one, as it does not know that it is a template.

Both are in `labels.toml`, beside the keys.

## Log

**Full Log**, at **Recent tasks**, has the last 20,000 things asked through this Atrium: when, with
which key and from which address, what, to which VM, and what came of it. It also has who signed in and
out, wrong keys, what a key's role did not allow, and what Atrium did by itself, as backups. Only an
administrator reads it, and **Export CSV** saves what the search finds.

Of a change of settings it has which ones, and never to what. It does not have what was typed in a
console or done in Limina's own app. It is in `atrium.db`, beside the keys, which an older Atrium does
not open any more once this one has.

## Snapshots

**Snapshots**, on a VM's page, keeps what a stopped VM is: the disks in its folder, its settings, its
TPM and its firmware's variables. **Go Back** makes it that again, and first takes a snapshot of how
it was, so that it can be undone. On an APFS volume one is instant and takes room only as the VM
changes; elsewhere it is a full copy.

They are in `snapshots/` in the VM's folder. They go to the Trash with it, are not in its clones, and
are on the same disk: they are no backup. A suspended VM has to be resumed and shut down first. One
that writes to a disk outside its folder cannot have any, and a CD-ROM is attached again as it was
but is not copied.

## Backups

**Backups**, on a VM's page, copies what a snapshot has to another folder, as on another disk, every
day or on a day of the week, and keeps the newest of them. Only an administrator schedules them, goes
back to one or deletes one; an operator can make one with **Back Up Now**.

- **A VM that is running is shut down for it**, and started again. Atrium asks whoever schedules it to
  agree to that, and a request without `"shut_down": true` is refused. On a disk with APFS the VM is
  off only for the shutdown and the start: its files are cloned within its folder, and copied to the
  backup folder once it is up again. One that was off stays off.
- One that has not shut down after five minutes is not forced to. It is left as it is, and the backup
  fails.
- A suspended VM is not backed up.
- Atrium has to be running at the time, and the Mac awake. If either comes more than half an hour
  late, a VM in use by then is not shut down, and that backup is left out. One that is off is backed up.
- The folder has to be there already, so that nothing is written where a disk is not connected.
- **New VM…**, beside a backup, makes another VM of it, to look something up or to try it out. It has
  a network address of its own, as a clone has, and the VM the backup is of can go on running.
- What came of each is in **Recent tasks**, and why the last failed is on the page.

Each is `<folder>/<VM> (<id>)/<time>/`, with the files in `files/`. To have a VM back whose folder is
gone, copy `files` to limina's library as `<name>.liminavm`. Schedules are in `backups.toml`, beside
the keys.

## Running hours

**Running hours**, in a VM's **Options**, has Atrium start it, shut it down, or both, on some days of
the week, in the Mac's time. A time to shut down that is earlier than the one to start is on the next
day. Only an administrator sets them.

- The guest is asked to shut down, and is not forced to. Nobody is asked first.
- A VM started or stopped by hand in between stays so until the next of its times.
- If the Mac was asleep or Atrium not running at the time, a start is made up for while the hours
  last, and a shutdown only within half an hour: later the VM is left to whoever uses it.
- A backup being made at the time is waited for.

They are in `hours.toml`, beside the keys.

## Alerts

Atrium notifies on the Mac it runs on when a scheduled backup fails or is left out, when a VM stops by
itself or is not started or shut down at its time, when less than 10 GB is free for VMs, and when a
disk in a guest is 90% full, which is known from limina's agent. Of a disk it does so once, until
there is room again. Each is in **Recent tasks** and the log too. **Alerts**, on a server's page,
turns each kind off and sends a test.

macOS shows them as Script Editor's, as Atrium is not an app. If none arrives, allow them in **System
Settings ▸ Notifications ▸ Script Editor**.

## Disk space

**Storage**, on a server's page, says what each VM, its snapshots and its backups take, and how full
the disk is. On APFS a snapshot shares with the VM's disk what has not changed since, so of snapshots
and backups it says what is theirs alone, which deleting them gives back. What two snapshots share and
the disk no longer has is in neither's, so deleting both can give back more. An administrator can also
delete the images downloaded for new VMs there. Disks outside a VM's folder are not counted.

## Deleting VMs

**Move to Trash**, in Options, deletes a stopped VM with the disks in its folder. Put it back from
the Trash on the Mac. Disk images elsewhere are not touched.

## The page

On the left are the servers and their VMs, and on the right what is chosen there, in tabs. A server
has its VMs, which can be picked to start or stop several, and its installer images; a VM has its
summary, **Console**, **Screen**, **Hardware** and **Options**. The address in the browser names the tab, so it
can be kept or sent. **+** over the servers adds one.

**System** is the distribution and release a VM runs, as "Debian 13". limina learns it from the guest
when it starts and keeps it with the VM, so a stopped one still says it; one that has not started since
limina could learn it shows a dash until it does. Its logo is before the VM's name, or a penguin for a
Linux without one here.

A VM's summary charts its CPU and memory over the last hour or day, and a server's those of its VMs
together, from what limina records while they run.

The **Memory** of a VM is what its guest says its programs use, out of what the VM has. Linux fills
most of the rest with files it read, which it gives up when it needs the room. What the VM **takes of
the Mac** is another figure: those files too, and the graphics and devices it takes to run it. So it
can be more than the VM's own memory. The chart, and the memory of a server, are of that one.

**Suspend** writes a VM's session to the disk, and
its next start goes on from there; a guest that cannot go quiet, as one with a shared folder, is
woken again.

The name and role at the right of the top bar open a menu with **Keys**, for an administrator, and
**Sign Out**. On a narrow page it is a picture of a person.

The button at the left of the top bar hides the servers and VMs, for more room, and shows them again.

**Recent tasks**, at the bottom, has the last 200 things asked through this Atrium, of other servers'
VMs too, with the key that asked and what came of them. What is asked in limina itself is not there.
It is kept in `atrium.db`, a SQLite file beside the keys.

What a server's VMs use is the sum of what limina measures of each: it is not all that Mac is doing.

## Settings and drives

**Hardware** and **Options** list what a VM has, with the settings of limina's own Settings window.
Choose a row and **Edit…** it, or double-click it. Nothing is written until **Save**, the disks
included, and what was changed in one tab is saved with the other's.

- A VM can have up to eight networks: **Add ▸ Network…** makes one after the first, NAT or bridged.
  The first has the SSH port, and turning it off turns off the others. It takes a limina that gives
  a VM several; an older one uses the first and says so. limina asks on the Mac before a VM joins a
  network it was not on before.
- **Port forwarding** has ports of the Mac lead to the guest's, over TCP and with a NAT network. They
  are open to the programs of that Mac only, at `localhost`. Its dialog saves them by itself, and a
  running VM has them at once. It takes a limina with `limina forward`.
- **Add ▸ Shared folder…** gives the guest a folder of its Mac. It is at `/media/<name>` in a guest
  with limina's agent, and read-only unless **Let the guest change it** is on. Without the agent,
  `mount -t virtiofs limina-<name> <where>` does it. In the guest its files belong to the number the
  Mac's user has, mostly 501: other users there can read them as on the Mac, and change them with
  `sudo`. Whoever starts the VM next is asked to agree to
  the folder. A VM that has one cannot be suspended.
- Otherwise a VM has to be stopped. A suspended one lets only its name, colour, reclaim and SSH port change.
- A disk only grows, and only a raw image. The guest's partition and file system come after it: once
  the VM runs again, **Grow…** beside the disk on its **Summary** gives them the new space, while
  they are in use. It takes limina's agent in the guest, a limina with `limina agent --grow`, and
  ext4, XFS or Btrfs. Only what is free right after the partition is used: with another partition
  in between, as Debian's installer puts the swap, or with LVM or encryption, the page says so, and
  it is done with the guest's own tools. A VM made from a system image mostly does all of this by
  itself when it starts.
- Detaching leaves the image where it is. The first disk stays attached.
- **Window** decides whether a start opens one on the Mac. Without it the VM runs in the background,
  reached by its serial console or SSH, and by its **Screen** if that is on. limina needs such a VM
  to have its firmware named, so Atrium keeps a copy of limina's in the VM's folder
  (`atrium-efi.fd`) and brings it up to date at each start.
- Comments in `vm.toml`, and settings Atrium does not know, are kept.

## Serial console

It shows the firmware, the boot menu and whatever the guest prints on its serial line, and goes on
from one start to the next. While the VM is stopped it shows the end of its last run. Most guests
use only their display: set **Serial console** in Hardware to have Linux print, and offer a login,
here.

It only watches until you allow typing. limina keeps typing off because the line can be a root
shell, and its switch (`limina debug <vm> lever console-input`) is for the whole VM: while it is on,
any program running as you can type there. Atrium turns it off again when the last console that
types is closed, or when Atrium is ended. If Atrium is killed outright it stays on until the VM
stops.

**Expand** gives the console the whole browser page. It keeps its 80 columns by 24 lines, which is
all a serial line can have, so what grows is the text. Its buttons come back when the pointer moves;
**Collapse**, or Escape while you are not typing, ends it.

On the WebSocket, binary messages are the line's bytes in either direction. The text messages `type`
and `watch` ask to type and to stop; those from the server are JSON, saying whether the line is
live and whether typing is on.

## Screen (a trial)

**Screen**, beside a running VM, shows its main display and, when you allow it, takes your keyboard
and mouse. A VM without a window has a display only with **Screen** on under Display in its Hardware, and with a
limina that knows `offscreen` under `[display]`: limina's own releases do not yet, and start such a
VM without one.

**Expand** gives the screen the whole browser page, and scales the picture to fit. **Collapse**, or
Escape while you only watch, ends it. While the VM has your keyboard and mouse the buttons stay out
of its way: move the pointer to the top edge of the page for them.

Desktops turn the screen off after some minutes without use. The page then says so, and **Wake
Screen** moves the guest's pointer a little to have it on again; the guest may ask for its password.
It takes an operator's key.

limina sends the screen as H.264 video from the Mac's own encoder, and once nothing moves, the last
frame exact. No more than three frames are on their way at once: a slow connection gets fewer of
them, and of a lower quality, but not late ones. Four can watch a VM at once. Measured with a Debian
desktop at 1280×800, in Chrome on the same Mac (an 8-core, 8 GB one):

| | as video | as pictures |
|---|---|---|
| a key press to the repainted page, in the middle of 24 | 18 ms | 27 ms |
| the same, at most | 23 ms | 41 ms |
| a terminal scrolling all the time, frames a second | 29 | 27 |
| Mbit/s meanwhile | 10 | 39 |
| CPU meanwhile, in percent of one core: limina, Atrium | 10, 1 | 13, 2 |
| CPU while nothing changes | 0, 0 | 4, 1 |

It is sent as pictures, PNGs of limina's debugging aid `capture still`, when the limina is an older
one, or when the browser plays no video on this page: browsers do only on `localhost` and over HTTPS.

**The clipboard** is shared while the VM has your keyboard and mouse, and the screen comes as video.
Text you copy in the guest goes to your clipboard; where the browser does not allow that, a button
offers it. Command-V on a Mac, or Ctrl-V elsewhere, gives the guest your text and then presses Ctrl-V
there, and with Shift, Ctrl-Shift-V, which terminals want. The guest needs limina's session helper or
`spice-vdagent`, which most desktops install. The clipboard of the Mac that runs the VM is not
touched.

Input is a debugging aid of limina's, the `input-inject` lever, which other programs you run can use
too while it is on. There is no sound, only the main display is shown, and the pointer keeps the
browser's shape. Keys the browser or macOS keeps, such as Command-W, do not reach the guest.

## How it is built

- `src/limina.rs`: the part of limina that finds VMs and reads their state, carried over because
  limina keeps it in a binary. It names the commit it came from. It only reads.
- `src/control.rs`: makes, starts and stops through the `limina` command, so limina's checks apply.
- `src/mac.rs`: what the Mac offers a VM: its size, interfaces and resolutions.
- `src/settings.rs`: changes `vm.toml` and the disk images, by the rules of limina's own Settings
  window, since its command has no verb for that.
- `src/keys.rs`, `src/tries.rs`, `src/identity.rs`, `src/server.rs`: the keys, slowing down wrong
  ones, the certificate, and the HTTP side.
- `src/access.rs`: the roles, and what each request needs.
- `src/cli.rs`: `atrium vm` and `atrium api`, which ask a server that runs.
- `src/login.rs`, `src/hours.rs`: starting at login, and the running hours.
- `src/alerts.rs`: the notifications on the Mac.
- `src/catalogue.rs`, `src/uploads.rs`: the system images for new VMs, and the ISOs sent from a browser.
- `src/clone.rs`: says what a clone is made of, and makes it.
- `src/tasks.rs`: what was asked and what came of it, in SQLite, which is built into Atrium.
- `src/backups.rs`: backups, and making those that are due. What is in one is `src/snapshots.rs`'s.
- `src/labels.rs`: folders, tags and templates.
- `src/transfer.rs`: copies or moves a VM from one Mac to another.
- `src/space.rs`: what takes the disk space.
- `src/usage.rs`: adds up what limina recorded of its VMs' use.
- `src/servers.rs`: the other servers, and passing requests on to them.
- `src/console.rs`: the serial console, from the supervisor's own socket.
- `src/screen.rs`: the screen, a trial: limina's video passed on to the page, or pictures, and the
  clipboard. `web/screen.js` plays it with the browser's own decoder.
- `web/`: the page, plain files built into the program. The terminal is
  [xterm.js](https://xtermjs.org) 6.0.0, in `web/vendor/`.

`cargo test` runs without Limina.app, against a stand-in for its command.

The pages are styled with [Tailwind CSS](https://tailwindcss.com). `web/app.tailwind.css` names every
colour, text size and radius there is, by what it is for, and takes Tailwind's own away. `web/app.css` is generated from
`web/app.tailwind.css` and the classes used in the pages, and is committed, so building Atrium needs
only Rust. After changing a class, a page or `app.tailwind.css`, make it again with Node:

```
npm install
npm run css
```

and then build Atrium, which carries the file inside it.

## Next

- Sound on the Screen page, which needs limina to hand that out as it does the video.

## License

GPL-2.0-only WITH LicenseRef-limina-exception, as limina, whose code is in it. See `LICENSES/`,
which also has xterm.js's (MIT) and where the logos of the distributions are from. Those are trademarks of
their owners, and only say what a VM runs.
