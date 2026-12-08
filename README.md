<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="media/logo-dark.png">
    <img src="media/logo.png" alt="quick-serve" width="520">
  </picture>
</p>

<p align="center">
  <b>Serve a folder over HTTP, WebDAV, FTP, TFTP and NFS, and give a board an address over DHCP, in one command.</b><br>
  Zero config, a single binary, with or without a GUI, on Linux, Windows and macOS.
</p>

<p align="center">
  <a href="https://github.com/joaofl/quick-serve/actions/workflows/rust.yml"><img src="https://github.com/joaofl/quick-serve/actions/workflows/rust.yml/badge.svg" alt="Build status"></a>
  <a href="https://crates.io/crates/quick-serve"><img src="https://img.shields.io/crates/v/quick-serve.svg" alt="crates.io"></a>
  <a href="https://deps.rs/repo/github/joaofl/quick-serve"><img src="https://deps.rs/repo/github/joaofl/quick-serve/status.svg" alt="Dependencies"></a>
  <img src="https://img.shields.io/crates/l/quick-serve.svg" alt="MIT license">
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="media/screenshot-dark.png">
    <img src="media/screenshot-light.png" alt="The quick-serve window: a card per server, and the log of what was served" width="720">
  </picture>
</p>

## Quick start

Download `quick-serve` and `quick-serve-gui` for Linux (x86_64, arm64, armv7, armv6), Windows or macOS
from the [latest release](https://github.com/joaofl/quick-serve/releases/latest), or:

```sh
cargo binstall quick-serve        # the same binaries, with cargo-binstall
cargo install quick-serve         # or build them
```

Then:

```sh
quick-serve --http                # serve this folder on http://127.0.0.1:8080/
quick-serve -b=0.0.0.0 --http     # ... to the whole network
quick-serve-gui                   # or pick everything in the window
```

## Motivation

As an embedded software engineer, I routinely encounter the need for seamless file transfers between host and target 
devices in the course of various development tasks. Whether the objective is upgrading a system image, booting a Linux 
Kernel from the bootloader, retrieving packages from remote repositories, fetching a Git repository or sharing files with 
your colleague next desk, the constant requirement is a quick and straightforward file server. The capability to promptly 
set up an FTP, TFTP, or HTTP server proves to be a time-saving and efficient solution in navigating the most diverse 
file exchange scenarios.

I developed this application as an exercise in learning Rust because I couldn't find a solution that seamlessly served 
multiple protocols, was headless, and supported various platforms. Unlike many dedicated servers tailored for either 
Windows or Linux, with or without a UI, my app aims to bridge the gap by offering a versatile, multi-platform, and 
protocol-agnostic solution.

## Features

| | |
|---|---|
| **HTTP** | Directory listings (or `index.html` when present), a folder as a zip file (*Download all as zip*, or `?zip` after a folder's URL), streaming of large files, resumable and partial downloads (`Range`, one range or several, e.g. `wget -c`, `curl -C -`, download managers), `HEAD`, content types, and an access log. |
| **WebDAV** | The HTTP server is also a WebDAV share: mount it as a network drive (Files on GNOME and KDE, `davfs2`, Finder's *Connect to Server*, Windows' *Map network drive*). Read-only unless uploads are allowed. |
| **TFTP** | For bootloaders: bigger blocks and windows when the client asks for them (`blksize`, `windowsize`, `tsize`, as U-Boot and iPXE do), for much faster transfers. A log line per transfer. |
| **FTP** | Passive mode; anonymous, or with a login. |
| **NFS** | NFSv3 over TCP: mount the folder on a Linux or macOS machine, or boot a board from it (`nfsroot`). There is no portmapper, so the port is given when mounting: the log (and the *Copy* button of its card) says how. Symbolic links are shown as links, never followed by the server. Read-only unless uploads are allowed. |
| **DHCP** | Hands out addresses in the subnet of the interface it serves on (`.100` to `.199`, or the pool you choose), with that interface as the router. Meant for a point-to-point link to a target board. Leases are logged. |
| **Network boot** | With `--boot-file`, DHCP tells clients what to boot and where from (options 66 and 67, and the BOOTP fields): PXE, iPXE and U-Boot (`dhcp`) then fetch it over TFTP. |
| **Uploads** | Off by default: every server is read-only. With `-u` (or *Allow uploads* in the window), clients can upload over HTTP (`PUT`, e.g. `curl -T file http://host:8080/`, or the upload button of the listing, which also takes files dropped on the page), FTP, TFTP and NFS, and over WebDAV. Over WebDAV, FTP and NFS, clients can then also rename and delete. |
| **Login** | Off by default. With `--auth=USER:PASSWORD` (or *Login* in the window), HTTP and WebDAV (Basic authentication) and FTP ask for it; TFTP and NFS have no login. It is sent in clear text, so it keeps out the curious, not an attacker on the network. |
| **Scripting** | Exit after a number of transferred files (`-n`) or a timeout (`-t`), with a summary of what was served. The reachable URLs are printed, one per interface when bound to `0.0.0.0`. |

### The window

- A card per server: switch it on and off, see its status, address and counters, copy or open its URL
  (for NFS, copy the command that mounts it).
- The transfers in progress: who gets or sends what, how far along, how fast.
- Pick the interface to serve on from a list; type a folder with completion of its subfolders, browse for
  one, or drop one on the window.
- A color-coded log, filtered by level, protocol and text, that can be copied.
- Light and dark themes, zoom, and settings remembered between runs.
- Options given on the command line (`quick-serve-gui -d=images --http`) override the saved settings,
  and the servers named start with the window.

Shortcuts: <kbd>Ctrl</kbd>+<kbd>O</kbd> choose a folder, <kbd>Ctrl</kbd>+<kbd>Q</kbd> quit,
<kbd>Ctrl</kbd>+<kbd>+</kbd> / <kbd>Ctrl</kbd>+<kbd>-</kbd> zoom.

## Usage

```
Options:
      --headless                 Headless
  -b, --bind-ip=<IP>             Bind IP [default: 127.0.0.1]
  -d, --serve-dir=<PATH>         Directory to serve [default: .]
  -v, --verbose...               Verbose logging (-vv to include libraries)
  -u, --upload                   Let clients upload files (HTTP PUT, WebDAV, FTP, TFTP, NFS); over WebDAV, FTP and NFS, also rename and delete
      --dhcp-range=<FIRST-LAST>  Addresses the DHCP server hands out, e.g. 100-150 or 10.0.0.100-10.0.0.150 [default: .100-.199 of the bind IP's /24]
      --boot-file=<FILE>         File the DHCP server tells clients to boot (network boot), fetched over TFTP from the served folder
      --auth=<USER:PASSWORD>     Ask HTTP (and WebDAV) and FTP clients for this user and password (TFTP and NFS have no login)
  -t, --timeout=<SECS>           Stop serving and exit after SECS seconds
  -n, --max-transfers=<N>        Stop serving and exit after N files were transferred
      --http[=<PORT>]            Start the HTTP server [default port: 8080]
      --ftp[=<PORT>]             Start the FTP server [default port: 2121]
      --tftp[=<PORT>]            Start the TFTP server [default port: 6969]
      --nfs[=<PORT>]             Start the NFS server (NFSv3 over TCP) [default port: 11111]
      --dhcp[=<PORT>]            Start the DHCP server [default port: 6767]
  -h, --help                     Print help (see more with '--help')
  -V, --version                  Print version
```

`quick-serve` runs headless; `quick-serve-gui` opens the window (or runs headless with `--headless`).
The default ports are above 1024, so no privileges are needed; standard ports (`--tftp=69`,
`--dhcp=67`) need `sudo` on Linux.

### Examples

```sh
# Serve a kernel image over TFTP on the standard port, and exit once it was fetched
sudo quick-serve -d=build/images -b=0.0.0.0 --tftp=69 -n=1

# Give a board on a direct link an address, and serve its files
quick-serve -d=images -b=192.168.10.1 --dhcp --tftp --http

# ... handing out only 192.168.10.50 to 192.168.10.59
quick-serve -b=192.168.10.1 --dhcp --dhcp-range=50-59

# Boot a board over the network: it gets an address, and is told to fetch zImage over TFTP
sudo quick-serve -d=build/images -b=192.168.10.1 --dhcp=67 --tftp=69 --boot-file=zImage

# Boot a board with its root file system over NFS (kernel command line:
#   root=/dev/nfs rw ip=dhcp nfsroot=192.168.10.1:/,tcp,v3,port=11111,mountport=11111,nolock)
quick-serve -d=rootfs -b=192.168.10.1 --nfs --upload

# Mount a folder of another machine over NFS
quick-serve -d=build -b=0.0.0.0 --nfs
sudo mount -t nfs -o vers=3,tcp,port=11111,mountport=11111,nolock 192.168.10.1:/ /mnt

# Share a folder as a network drive (WebDAV), writable
quick-serve -d=shared -b=0.0.0.0 --http --upload
gio mount dav://192.168.10.1:8080/           # or open it in a file manager

# Collect logs from a board: let it upload over TFTP or HTTP
quick-serve -d=logs -b=0.0.0.0 --tftp --http --upload
curl -T dmesg.txt http://192.168.10.1:8080/

# Share a folder for 10 minutes, with a password; it can be fetched whole as a zip
quick-serve -d="$HOME/Downloads" -b=0.0.0.0 --http -t=600 --auth=guest:s3cret
curl -u guest:s3cret -o downloads.zip "http://192.168.10.1:8080/?zip"

# Open the window with HTTP already running
quick-serve-gui -d="$HOME/Downloads" -b=0.0.0.0 --http
```

## Build from source

```sh
git clone https://github.com/joaofl/quick-serve.git
cd quick-serve
cargo run --release --bin quick-serve-gui
```

Only a Rust toolchain is needed: no system libraries. On Linux, the folder dialog goes through the
desktop portal (`xdg-desktop-portal`, part of GNOME and KDE).

Without the GUI (a smaller binary, e.g. for a server or a board):

```sh
cargo build --release --no-default-features
```

An icon in the system tray, to keep serving with the window closed, is experimental: build with
`--features tray` (X11, Windows and macOS; on Wayland a window cannot be hidden).

### Cross-compiling

With [cross](https://github.com/cross-rs/cross) and Docker or Podman:

```sh
cargo install cross --git https://github.com/cross-rs/cross
./cross-build-all.sh
```

## Tests

```sh
cargo test
```

Besides unit tests, this runs:

- End-to-end tests of every server (`tests/e2e`): they start the real `quick-serve` binary and talk
  to it with clients built into the tests: small HTTP, WebDAV, FTP, TFTP and DHCP ones, and a real
  NFSv3 client ([nfs3_client](https://crates.io/crates/nfs3_client)).
- UI tests (`tests/ui.rs`): the app's UI code runs in a simulated window, in memory
  ([egui_kittest](https://crates.io/crates/egui_kittest)), and is used the way a person would,
  through its accessibility tree: clicking switches, typing in fields, reading what is shown, with
  the real servers behind it. No window opens, so they do not cover the OS side: window creation,
  the folder dialog, the clipboard.

No external tools, containers, display or privileges are needed: everything runs on `127.0.0.1`.
CI runs them on Linux, Windows and macOS.

The real window is covered by a smoke test (`tests/window.rs`): it starts `quick-serve-gui`, which
opens an OS window, and drives it over egui's inspection protocol: it switches HTTP on, downloads a
file, takes a screenshot, and quits with <kbd>Ctrl</kbd>+<kbd>Q</kbd>. It needs a display (on Linux
without one, run it under `xvfb-run`):

```sh
cargo test --features inspection --test window
```

The end-to-end tests can also run with the servers in the window: one `quick-serve-gui` window
opens, and each test in turn sets it up through its widgets (folder, address, uploads, login, DHCP
pool, boot file, ports) and switches its servers on, instead of starting the headless binary. The
few tests about the headless process itself (exit codes, `-n`, `-t`) are skipped. CI runs them
too, under `xvfb-run`:

```sh
QUICK_SERVE_E2E=gui cargo test --features inspection --test e2e
```

The window closes when the tests end; with `QUICK_SERVE_E2E_KEEP=1`, it stays open, to look around.

## Development

- **Screenshots**: the ones above are rendered from the app's UI code, offscreen. To update them (needs a GPU or
  a software Vulkan driver, and the default ports free):
  ```sh
  cargo test --test ui -- --ignored screenshots
  ```
- **Logo and icon**: drawn by `media/make-logo.py` (needs ImageMagick, Pillow and the Open Sans font):
  ```sh
  python3 media/make-logo.py
  ```
- **Inspection**: built with `--features inspection` and run with `EGUI_INSPECTION=1`, the window can
  be seen and driven by tools such as [egui_mcp](https://github.com/rerun-io/kittest_inspector), e.g.
  to let an AI agent try a change. It listens on a local port, so it is off by default.
- **Settings**: the window keeps its settings in the user's data folder; set `QUICK_SERVE_SETTINGS`
  to a file path to keep them elsewhere (e.g. a portable setup, or tests).
- **Windows, from Linux**: `./check-windows.sh` runs clippy for Windows and the tests under Wine, in a
  container (Podman or Docker), to catch what only breaks there before CI does.
- **Releases**: pushing a version tag (`git tag v0.5.0 && git push origin v0.5.0`) builds the binaries
  for every platform, publishes them as a GitHub release, and publishes the crate on crates.io
  (`.github/workflows/release.yml`, with the `CARGO_REGISTRY_TOKEN` secret). Run by hand from the
  Actions tab, it only builds them.

## Roadmap

### Protocols
- ✅ HTTP
- ✅ FTP
- ✅ TFTP
- ✅ DHCP
- ✅ NFS (NFSv3)
- ✅ WebDAV
- ⬜ HTTPS
- ⬜ SFTP: feasible in pure Rust ([russh](https://crates.io/crates/russh) and
  [russh-sftp](https://crates.io/crates/russh-sftp)), with a host key made on the first run
- ⬜ NFS over UDP, and a portmapper (to mount without giving the port)
- ⬜ SMB: there is no SMB server library in Rust yet (only clients); it would mean depending on
  Samba, so not planned. WebDAV covers mounting the folder as a drive.

### Interfaces
- ✅ Command line
- ✅ Window
- ⬜ Web interface
- ⬜ Terminal interface

### Functionality
- ✅ Serve `n` files and exit
- ✅ Serve for `t` seconds and exit
- ✅ Transfer rate, counters and a summary on exit
- ✅ Color-coded, filterable logs
- ✅ Uploads (HTTP, WebDAV, FTP, TFTP, NFS), off by default
- ✅ Choose the DHCP pool
- ✅ Network boot: the DHCP boot file (PXE, iPXE, U-Boot)
- ✅ Faster TFTP: block size and window size negotiation
- ✅ A login for HTTP and FTP
- ✅ A folder as a zip file
- ✅ Several ranges in one HTTP request
- ✅ Transfers in progress, in the window
- ✅ Prebuilt binaries for every release
- ⬜ More DHCP options (DNS, ...)
- ⬜ Tray icon, to keep serving with the window closed (experimental: `--features tray`)

## Author

Made by [João Loureiro](https://github.com/joaofl). Issues and pull requests are welcome.

## License

[MIT](LICENSE)
