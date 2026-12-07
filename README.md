# statime-windows

A PTP (IEEE 1588-2019) daemon for Windows, built on the
[Statime](https://github.com/pendulum-project/statime) Precision Time Protocol
library. It is a port of the `statime-linux` daemon and uses the same
configuration file format.

This is an unofficial port. It is not part of, nor endorsed by, the Statime
project.

It provides two binaries:

- `statime.exe`, the PTP daemon
- `statime-metrics-exporter.exe`, which exposes the state of the daemon as
  prometheus metrics

> **Status: experimental.** The daemon interoperates with `statime-linux` and
> steers the Windows system clock, but it has only been tested on one machine
> and one (virtual) network. Read [Quirks and limitations](#quirks-and-limitations)
> and [What has been tested](#what-has-been-tested) before relying on it.

## Quick start

Build with [rust](https://rustup.rs):

```
cargo build --release
```

Create a configuration file with a port for each network interface statime
should use (see [`statime.toml.example`](statime.toml.example)):

```toml
[[port]]
interface = "Ethernet"
```

The interface name is the name of the network connection as shown by
`Get-NetAdapter` or `ipconfig`. Then start the daemon from an elevated
(administrator) prompt:

```
.\target\release\statime.exe -c statime.toml
```

Without `-c`, the configuration is read from
`%ProgramData%\statime\statime.toml`.

See the [guide](docs/guide.md) for more detail, and the
[statime.toml man page](https://docs.statime.pendulum-project.org/man/statime.toml.5/)
of the Linux daemon for the configuration options the two have in common.

## Requirements

- Windows 10 or later. Timestamping by the network adapter driver requires
  Windows 11 or Windows Server 2022.
- Administrator rights (more precisely, the *Change the system time* user
  right) to adjust the system clock. Not needed when `virtual-system-clock` is
  enabled.
- A firewall rule allowing inbound UDP traffic on ports 319 and 320:

  ```
  New-NetFirewallRule -DisplayName "statime PTP" -Direction Inbound -Protocol UDP -LocalPort 319,320 -Action Allow
  ```
- The Windows Time service (`w32time`) must not be steering the clock at the
  same time.

## Quirks and limitations

### Timestamping

- **No hardware timestamping.** Timestamps from a PTP hardware clock in the
  network adapter are not supported. `hardware-clock` only accepts `auto`
  (the default) and `none`; statime refuses to start with `required` or a
  clock index.
- **Driver timestamps need driver support, and are untested.** On Windows 11
  and Server 2022, statime uses the software timestamps the adapter driver
  takes for sent and received packets, if the driver offers them and they are
  enabled in the advanced properties of the adapter. None of the adapters
  available during development (MediaTek Wi-Fi, a QNAP USB 5GbE adapter,
  Hyper-V virtual adapters) supported this, so this code path has only been
  exercised mechanically, never with a driver that produces real timestamps.
- **Otherwise timestamps are taken in the daemon.** Without driver support,
  statime timestamps packets itself at the moment it sends or receives them.
  This works with any adapter, but includes scheduling delays of the
  operating system. Expect synchronization in the order of tens of
  microseconds at best, and worse on a loaded machine.
- An adapter configured for *hardware* timestamps is treated as having no
  timestamping at all, with a warning.

### Network

- **No ethernet transport.** Only the `ipv4` and `ipv6` network modes are
  supported; statime refuses to start with `network-mode = "ethernet"`.
- **Firewall.** Without an inbound rule for UDP 319 and 320, the Windows
  firewall only lets PTP messages through for a short while after statime
  sent something from the same port. The symptom is a port that keeps
  switching between the slave and master states, while a port that is master
  appears to work fine. On centrally managed machines, policy can cause
  locally created firewall rules to be ignored for some network profiles.
- **Sockets are not bound to an interface.** Windows has no equivalent of
  `SO_BINDTODEVICE`. Statime binds to all interfaces and filters received
  packets on the interface they arrived on.
- **Two instances on one machine cannot see each other**, because looping
  back of multicast is disabled (as it is in `statime-linux`).
- **Interface names** are those of the Windows network connections, for
  example `"Ethernet 2"`, matched case insensitively. The adapter description
  is accepted as well.

### The system clock

- **TAI offset.** Windows does not maintain a TAI clock or a TAI-UTC offset.
  Statime keeps track of the offset itself, starting with the value of the
  `tai-offset` option (37 seconds by default) until a PTP master announces the
  actual offset. This option does not exist in `statime-linux`, where the
  offset of the kernel is used. A Linux kernel starts with an offset of 0
  unless something on that system sets it, so with a `statime-linux` master
  that has no external time source, check that both sides agree. If they do
  not, statime will step the system clock by the difference.
- **Do not use a virtual machine on the same host as master.** The clock of a
  Hyper-V or WSL guest follows the clock of the Windows host. Synchronizing
  the host to such a guest creates a feedback loop; combined with a TAI offset
  mismatch this moved the host clock forward by 37 seconds every 40 seconds
  during testing.
- **Leap seconds** announced over PTP are not passed on to Windows.
- **Frequency resolution** is 0.1 ppm (`SetSystemTimeAdjustmentPrecise`).
- **Steps use an undocumented API.** The documented `SetSystemTime` only has
  millisecond resolution, so the clock is stepped with `NtSetSystemTime`.
  Steps were measured to land within about 10 microseconds of the request.
- **The frequency adjustment outlives the daemon.** When statime stops, the
  last frequency adjustment stays in effect until something else (such as the
  Windows Time service, or a reboot) changes it.
- **The Windows Time service** will counteract statime if both adjust the
  clock. Disable it on machines where statime synchronizes the clock. How the
  two behave when running side by side has not been tested.

### Operation

- **No service integration.** The daemon is a console application and does
  not register itself with the Windows service manager. Use a scheduled task
  or a service wrapper to start it automatically.
- **No packages.** There are no installers or precompiled binaries.
- **Observability uses a named pipe** instead of a unix domain socket. The
  `observation-path` must be the name of a pipe, for example
  `'\\.\pipe\statime-observe'`. Everyone on the machine can read the state
  from the pipe; there is no `observation-permissions` option.
- **Configuration file permissions are not checked.**
- The example configuration needs at least one `[[port]]` section before it
  is accepted, as with `statime-linux`.

## What has been tested

On a single Windows 11 laptop, against `statime-linux` 0.5.0 running in a WSL
virtual machine on the same host:

- Windows as master with Linux as slave: IPv4 and IPv6, with both the E2E and
  P2P delay mechanisms.
- Windows as slave with Linux as master: IPv4 with both delay mechanisms.
  These runs were disturbed by a firewall policy on the test machine.
- Two ports in one daemon, and the metrics exporter.
- Stepping and frequency adjustment of the real system clock, measured against
  the performance counter (`cargo test -- --ignored` from an elevated prompt;
  this briefly disturbs the system clock).

Not tested: timestamps from a network adapter driver, a physical PTP network,
a hardware grandmaster, long running operation, and Windows 10.

## Differences in configuration with statime-linux

| Option | statime-windows |
| --- | --- |
| `interface` | name of the Windows network connection |
| `network-mode` | `ipv4` or `ipv6` only |
| `hardware-clock` | `auto` or `none` only |
| `tai-offset` | new, TAI-UTC in seconds until a master provides it (default 37) |
| `observation-path` | name of a named pipe |
| `observation-permissions` | does not exist |

## License and attribution

This project is licensed under the [MIT license](LICENSE).

It is derived from `statime-linux`, part of
[Statime](https://github.com/pendulum-project/statime), which is
Copyright (c) 2022-2023 Tweede Golf and Contributors and licensed under the
Apache License, Version 2.0 or the MIT license, at the licensee's option. It
is used here under the MIT license. The configuration, logging, TLV
forwarding and metrics code is taken from `statime-linux` with small changes,
and the structure of the daemon follows it closely; the clock, network
interface, socket and named pipe code is specific to this port.

Statime is a project of the
[Trifecta Tech Foundation](https://trifectatech.org/projects/statime/), and
was originally developed by [Tweede golf](https://tweedegolf.nl). All credit
for the PTP implementation itself goes to them.
