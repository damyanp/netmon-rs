# netmon-rs

A native Windows network monitor. It continuously pings a set of targets and
shows live latency, packet loss, and history in a WinUI 3 desktop window.

Built in Rust with [windows-rs](https://github.com/microsoft/windows-rs), using
`windows-reactor` and `windows-canvas`. The dashboard renders on demand with
`CanvasImageSource` + Direct2D (no animated swapchain).

## Features

- **Per-target cards** — name, IP, current latency, packet-loss %, and a
  sparkline of recent samples.
- **Device network details** — active IPv4 addresses, subnet prefixes, gateways,
  DHCP servers, and current lease times.
- **Adaptive ping interval** — the default **Auto** mode pings every 10 s while
  everything is healthy, snaps to 1 s the instant any target drops a packet, then
  backs off through 2 s and 5 s after each run of ten clean rounds. The header
  shows the current pace; a fixed interval can still be chosen instead.
- **Staggered pings** — targets are pinged one at a time, round-robin, spread
  evenly across the interval rather than all at once. Echo requests use native
  Windows IPv4 ICMP, without launching `ping.exe`. Hostnames resolve afresh for
  each sample using the first IPv4 answer; IPv6-only hosts are not supported.
  Replies below 1 ms are recorded as 1 ms.
- **Time-weighted packet loss** — loss % weights each sample by the time it
  stands for, so an outage sampled at 1 s doesn't outweigh the healthy stretches
  sampled at 10 s around it.
- **Latency chart** — all targets over a configurable time window, with red
  markers where pings were dropped. The x axis always spans the full window and
  scrolls twice a second, so data slides left instead of stretching to fit.
  Samples from before a target existed show as gaps, not loss. Download and
  upload bandwidth bars are stacked by default and can be switched to overlaid.
- **Settings pane** — adjust the ping interval and display window, clear history,
  configure packet-loss notifications, test Windows notification delivery, and
  add/edit/reorder/remove targets.
- **Packet-loss alerts** — after 10 samples, a native Windows notification fires
  once when any configured target rises above the threshold (15% by default).
  The alert uses the selected display window and re-arms after recovery.
- **Target editor** — full-detail form for each target. Optionally pin a target
  to a MAC address so it self-heals to the right IP via the ARP table, with a
  **Resolve** button that looks up the MAC for the entered host.
- **Bounded LAN discovery** — missing pinned MACs can trigger automatic /24
  discovery with at most 16 concurrent native probes. Discovery still blocks
  monitoring: 254 addresses at a 200 ms timeout can take roughly 3.2 s plus the
  existing 2.5 s post-scan wait and overhead. The Resolve button primes ARP
  even when the host does not answer ICMP.
- **Native neighbor lookup** — Resolve and MAC-pinned healing read the Windows
  IPv4 neighbor cache in-process using `GetIpNetTable2`, without `arp.exe`.
  Lookup is local-LAN only; incomplete or zero-MAC entries are ignored, while
  usable cached entries need not have answered ICMP. Duplicates prefer entries
  not marked unreachable, then the lowest interface index, numeric IP and MAC.
  This is deterministic but does not determine the routed adapter on overlapping
  networks. Native read failures are logged and skip healing/discovery for that
  pass; ordinary missing neighbors still trigger the existing discovery policy.
- **Clean startup** — history is cleared on launch, so you never see stale
  pre-run loss.

Targets, ping interval, window size, and the alert threshold persist to
`settings.json` next to the executable. Notification presentation is subject to
Windows notification permissions and Focus Assist. A fresh install starts with
your detected gateway plus two well-known internet endpoints.
Gateway discovery uses the native Windows adapter API, without a subprocess
or dependency on DHCP lookup. It selects the first IPv4 gateway on an active
adapter with an IPv4 address in native enumeration order, not by route metric;
this order may differ from `ipconfig` on machines with multiple adapters.
If no gateway is available or discovery fails, it falls back to `192.168.1.1`.

## Requirements

- Windows 10/11
- Rust (edition 2024, see `Cargo.toml` for the pinned toolchain)
- The [Windows App Runtime](https://learn.microsoft.com/windows/apps/windows-app-sdk/downloads).
  The app is framework-dependent; if the runtime is missing it offers to install
  it on first launch.

## Build & run

```powershell
cargo run --release
```

The debug build works too (`cargo run`); the release profile builds with
`panic = "abort"`.

## Installer

Build a per-user Windows installer (no admin required) with
[Inno Setup](https://jrsoftware.org/isinfo.php):

```powershell
powershell -ExecutionPolicy Bypass -File installer\build-installer.ps1
```

The script reads the version from `Cargo.toml`, builds the release binary,
installs the Inno Setup compiler via `winget` if it's missing, and writes
`installer\Output\NetworkMonitor-Setup-<version>.exe`. Pass `-SkipBuild` to
reuse an existing `--release` build.

The installer deploys to `%LOCALAPPDATA%\Programs\Network Monitor`, adds Start
Menu (and optional desktop) shortcuts, and registers an uninstaller. Because the
app is framework-dependent, first launch offers to install the Windows App
Runtime if it isn't already present.

## License

See [LICENSE](LICENSE).
