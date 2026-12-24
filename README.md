<div align="center">

<img src="packaging/icon_large.png" alt="Punktfunk" width="130">

<br>
<br>

[![Build](https://github.com/punktfunk/client-webos/actions/workflows/build.yml/badge.svg)](https://github.com/punktfunk/client-webos/actions/workflows/build.yml)
[![Release](https://img.shields.io/github/v/release/punktfunk/client-webos?color=6c5bf3&label=release)](https://github.com/punktfunk/client-webos/releases/latest)
[![Downloads](https://img.shields.io/github/downloads/punktfunk/client-webos/total?color=a79ff8&label=downloads)](https://github.com/punktfunk/client-webos/releases/latest)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-d2c9fb)](#license)

**Native LG webOS TV client for [Punktfunk](https://git.unom.io/unom/punktfunk) — low-latency desktop & game streaming.**

</div>

---

Targets webOS 5 and later (developed and verified live on an **LG CX, webOS 5.6** and an
**LG G5, webOS 10**), packaged as a homebrew `.ipk`. webOS 3.5–4.x gets H.264 SDR through the
older NDL interface. Built directly on the upstream `punktfunk-core` crate (a pinned git dependency — see
`Cargo.toml`).

The app is originally developed by [dyptan.io](https://github.com/dyptan-io) and donated to
[Punktfunk](https://github.com/punktfunk) organization. Built on the [Punktfunk](https://git.unom.io/unom/punktfunk)
project by **Enrico Bühler ([unom](https://unom.io))** — all credit for the protocol and host implementation belongs there.
This repo is only the webOS-specific client: a host for Punktfunk's shared controller shell (Skia on GL over an SDL3 window), NDL DirectMedia hardware video decode, and webOS packaging.

<details>
<summary><b>Screenshots</b></summary>

<p align="center">
  <img src="assets/screenshots/controller-ui-home.jpg" width="48%" alt="Hosts">
  <img src="assets/screenshots/console-kit-home.jpg" width="48%" alt="Games">
  <img src="assets/screenshots/console-kit-settings.jpg" width="48%" alt="Settings">
  <img src="assets/screenshots/controller-ui-game.jpg" width="48%" alt="Launching a game">
</p>

</details>


## Features

- **Video** — up to 4K120 with HDR. H.264, HEVC or AV1, decoded by the TV's hardware media
  pipeline (NDL DirectMedia). AV1 HDR unverified. Other webOS clients report AV1 at 120 fps
  looking no smoother than 60, so HEVC is the pick for 120.
- **Bitrate** — Automatic mode adjusts to the network, or set a fixed rate from 10 to 200 Mbps.
  A per-host network speed test measures over the real data plane and applies a recommended rate.
- **HDR calibration** — press the remote's **Blue** button in the menu to measure the panel's black,
  peak and full-screen levels against the Windows HDR Calibration patterns, played on the video
  plane. The host then renders to that volume.
- **Audio** — stereo, 5.1 or 7.1 Opus, decoded in software on the TV. An experimental
  stereo or 5.1 route hands the Opus to the TV's media pipeline instead.
- **Library** — the host's game library, custom collections and ordering.
- **Settings profiles** — Punktfunk's shared profiles: a named set of overrides (resolution,
  frame rate, bitrate, codec, HDR, audio, controller) bound to a game, picked per launch, or
  set as a host's default. The same profiles every other client edits.
- **Interface** — Punktfunk's shared controller UI, the same one the desktop and Android clients
  use. Driven by a game pad, the Magic Remote, or a keyboard and mouse.
- **Input** — Magic Remote pointer, gamepads, USB keyboard and mouse. Mouse mode Desktop
  (absolute pointing, the default) or Capture, set globally or per profile; the Red button
  right-clicks.
- **DualSense** — adaptive triggers, lightbar, player LEDs, touchpad, gyro, speakers and haptics over
  Bluetooth and wired (see the note below).
- **Hosts** — LAN discovery (mDNS) or add a host by IP; PIN pairing with persisted trust, per-host settings.
- **Host power** — Wake-on-LAN starts a sleeping host from the TV, and a paired host that grants
  those rights can be put to sleep or shut down from its card.

> **Controller advanced features need newer webOS version.** Over Bluetooth, haptics, triggers, speakers,
> touchpad and lightbar all rely on the kernel's `hid-playstation` driver, which LG ships only on webOS versions 10+.
> On webOS 5.x (e.g. the CX) the pad still works as an *input*, but no feedback reaches it. A
> DualSense connected by cable does not need the driver for its touchpad and motion, and [DS5Dongle](https://github.com/awalol/DS5Dongle)
> connected to the TV can provide even better performance.

## Installing

**Via Homebrew Channel** (recommended — installs/updates from the TV, no laptop needed):

1. Install [Homebrew Channel](https://www.webosbrew.org/) on the TV.
2. Homebrew Channel → Configuration → Add repository →
   `https://raw.githubusercontent.com/punktfunk/client-webos/main/repo.json`
3. Punktfunk now appears in the Homebrew Channel app list.

That repository serves a build of every commit on `main`. Tagged
[releases](https://github.com/punktfunk/client-webos/releases) reach the TV through the central
webosbrew repository instead.

**Directly onto a TV** (Developer Mode required): `task deploy TV_HOST=root@<tv-ip>`.

## Troubleshooting

### This TV blocks the app from its video decoder

TVs with a `k3lp` or `k5lp` chip (webOS 3.5–4.x) start sideloaded apps in a sandbox that leaves
out the decoder's device. The log names it: `jailer config leaves /dev/rtkmem unreadable`. The TV
needs LG's current sandbox configuration, `jail_app.conf` and `jail_app.conf.sig` in
`/media/developer/`.

- **Rooted TV:** install the `fetch-jailer-conf` script from
  [mariotaku's init scripts](https://gist.github.com/mariotaku/fab3ee34fae3415c8213d1a1639a6aff)
  and restart the TV. It downloads both files from LG.
- **Developer Mode only:** turn Developer Mode off, restart the TV, turn it on again and install
  Punktfunk again. The Developer Mode app then downloads both files. Turning it off removes
  every sideloaded app.

### The picture lags at 4K120

If the picture runs further and further behind your input, up to several seconds, the TV's decoder
can't keep up. The app shows a message when it notices. The simple fix is a lower bitrate.

With an NVIDIA host that has two or more video encoders, you can keep the bitrate instead:

1. On the host, add these lines to `host.env` (Windows: `%ProgramData%\punktfunk\host.env`) and
   restart it. The default preset, P1, is the hardest for the TV to decode.

   ```
   PUNKTFUNK_NVENC_PRESET=3
   PUNKTFUNK_SPLIT_ENCODE=2
   ```

2. On the TV, turn on **Settings → Split encoding** (an advanced setting). Preset 3 needs it: without
   it, one RTX 4090 encoder managed only 108 fps.

| Encoders | GeForce RTX desktop cards |
| --- | --- |
| Two or more | 4070 Ti, 4070 Ti Super, 4080, 4080 Super, 4090, 5070 Ti, 5080, 5090 |
| One: lower the bitrate | every other 40 and 50 card, all 20 and 30 cards |

NVIDIA lists [laptop and other cards](https://developer.nvidia.com/video-encode-decode-support-matrix).
Tested on an LG G6 with an RTX 4090. If the picture breaks up on another TV, turn the setting off and
[tell us](https://github.com/punktfunk/client-webos/issues) the model.

### Less delay: cap the game's frame rate

A game that runs faster than the stream makes each frame wait longer on the host. On Windows, the
RTSS Frame Cap plugin caps the game while you stream and puts your own limit back afterwards:

1. Install [RivaTuner Statistics Server](https://www.guru3d.com/download/rtss-rivatuner-statistics-server-download/)
   (RTSS) and turn on **Start with Windows** in it.
2. In the host's console, install **RTSS Frame Cap** from **Plugins**.
3. Let the plugin change RTSS's limit: run the one command in the
   [plugin guide](https://docs.punktfunk.unom.io/docs/plugin-setup#rtss-frame-cap) as administrator.
4. Start the stream, then the game.

The cap matches the stream's frame rate. We tested just below it, at 119.88 fps, with this in
`%ProgramData%\punktfunk\plugin-state\rtss\config.json`:

```json
{ "enabled": true, "offset": -0.12 }
```

At 4K120, frames then waited about 3.4 ms on the host instead of 5 to 7 ms, and the TV skipped about
half as many. This won't fix a lag of seconds; for that, see the section above.

## Development

Everything is a [go-task](https://taskfile.dev) target. Bare targets run natively and need a
Linux-aarch64 host with Rust installed (that's how CI runs).

| Task | What it does |
| --- | --- |
| `task build` | Compile a release binary |
| `task package` | Build + package `dist/*.ipk` |
| `task deploy TV_HOST=root@<tv-ip>` | Build, package, install, and launch on a real TV (via [ares-cli-rs](https://github.com/webosbrew/ares-cli-rs)); add `TELEMETRY=auto` to stream logs here |

For local dev prefix any target with `docker:` (`task docker:build`, `task docker:package`, …) —
same logic in an ephemeral `docker run`, so only Docker is required, no local Rust/NDK install (the
cross-toolchain image is Linux-aarch64-only; works on amd64 hosts via QEMU). `task --list` shows
the rest.

`deploy` settings such as `TV_HOST` and `SSH_KEY` can be set in a local `.env` — see
[`.env.example`](.env.example). Architecture and on-device gotchas live in
[`docs/NOTES.md`](docs/NOTES.md) and [`AGENTS.md`](AGENTS.md).

## Use of AI

This project uses AI for writing code. The rules the agents follow are in [AGENTS.md](AGENTS.md).

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache 2.0](LICENSE-APACHE), matching upstream Punktfunk,
at your option.
