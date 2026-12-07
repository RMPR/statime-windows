# Statime on Windows

`statime-windows` provides the statime PTP daemon and metrics exporter for Windows. It uses the same configuration format as the linux daemon ([statime-linux](https://github.com/pendulum-project/statime)), with a few differences described below.

## Building

There are currently no precompiled packages for Windows. With [rust installed](https://rustup.rs), build the binaries from a checkout of the repository with
```
cargo build --release
```
This produces `statime.exe` and `statime-metrics-exporter.exe` in `target\release`.

## Configuring interfaces

By default, statime reads its configuration from `%ProgramData%\statime\statime.toml` (usually `C:\ProgramData\statime\statime.toml`). A different location can be given with the `-c` command line option.

For each network interface, add a section like
```toml
[[port]]
interface = "Ethernet"
network-mode = "ipv4" # or "ipv6"
```
The interface name is the name of the network connection, as shown by `ipconfig` or
```
> Get-NetAdapter

Name       InterfaceDescription                 ifIndex Status
----       --------------------                 ------- ------
Ethernet   Intel(R) Ethernet Controller I226-V        7 Up
```
When the name in the configuration does not match any interface, statime lists the names of the available interfaces in its error message.

The `ethernet` network mode is not available on Windows.

## Timestamping

The precision of PTP depends on how close to the wire packets are timestamped. Hardware timestamping using a PTP hardware clock, as available on linux, is not supported on Windows, so `hardware-clock` can only be `auto` (the default) or `none`.

On Windows 11 and Windows Server 2022 and newer, network adapter drivers can timestamp packets in software, right before they are handed to (or after they are received from) the hardware. Statime uses these timestamps when the driver provides them, which shows up in the log as
```
Interface "Ethernet": using timestamps from the network adapter driver
```
For many adapters this needs to be enabled first, typically through a `Software Timestamp` setting in the advanced properties of the adapter. Statime cannot use the hardware timestamps some adapters offer through a similar setting.

Without support from the driver, statime timestamps packets itself when sending and receiving them:
```
Interface "Ethernet": network adapter does not timestamp packets, using timestamps taken by statime
```
This works with any network adapter, but the timestamps then include scheduling delays of the operating system, which limits the precision that can be reached.

## Firewall

PTP uses UDP ports 319 and 320, with messages sent to multicast addresses. The Windows firewall needs to allow this traffic to reach statime, for example with (from an elevated powershell)
```
New-NetFirewallRule -DisplayName "statime PTP" -Direction Inbound -Protocol UDP -LocalPort 319,320 -Action Allow
```
Without this, the firewall only lets through messages for a short while after statime itself sent something from the same port. The symptom of that is a port which keeps switching between the slave and master states. Note that on centrally managed machines, the policy can cause locally created firewall rules to be ignored for some network profiles.

## The system clock

To adjust the system clock, statime needs the *Change the system time* user right, which in practice means it has to be started as administrator. It will refuse to start without it.

The Windows Time service also adjusts the system clock, and would counteract statime. Stop and disable it on machines where statime synchronizes the clock:
```
Stop-Service w32time
Set-Service w32time -StartupType Disabled
```

If statime should only take part in the PTP network without touching the system clock (for example to act as a master based on the system clock, or for testing), add
```toml
virtual-system-clock = true
```
to the configuration. Administrator rights are not needed in that case.

Windows does not keep track of the difference between TAI (the timescale normally used by PTP) and UTC (used by the system clock). Statime therefore keeps track of it itself. It starts with the value of the `tai-offset` option, and uses the actual value as soon as a master in the PTP network provides it:
```toml
tai-offset = 37 # seconds, this is the default
```
This option takes the role the TAI offset of the kernel has on linux. Be careful when the master is a linux machine that does not have an external time source providing the offset: a linux kernel starts out with an offset of 0, unless something on that machine has set it. If the two sides disagree, statime will step the system clock by the difference (37 seconds).

## Starting the daemon

Statime runs as a console application:
```
> statime.exe -c C:\ProgramData\statime\statime.toml
```
It does not integrate with the Windows service manager. To start it automatically, use a scheduled task or a service wrapper.

## Exporting metrics

The metrics exporter works as [on linux](https://docs.statime.pendulum-project.org/guide/exporting-metrics/), with the daemon making its state available on a named pipe instead of a unix socket:
```toml
[observability]
observation-path = '\\.\pipe\statime-observe'
```
After restarting statime, run `statime-metrics-exporter.exe` with the same configuration file. The metrics are then served on `127.0.0.1:9975/metrics`. Any user on the machine can read the state from the pipe, so the exporter does not need to run as administrator. The `observation-permissions` option does not exist on Windows.
