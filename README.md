<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/EL4CTEO/rust-blender-mcp/main/docs/wordmark.png">
    <source media="(prefers-color-scheme: light)" srcset="https://raw.githubusercontent.com/EL4CTEO/rust-blender-mcp/main/docs/wordmark-light.png">
    <img src="https://raw.githubusercontent.com/EL4CTEO/rust-blender-mcp/main/docs/wordmark.png" alt="rust-blender-mcp" width="520">
  </picture>
</p>

<p align="center"><b>Blender MCP, in Rust. 30x faster tool calls.</b></p>

<p align="center">
  <a href="https://trendshift.io/repositories/396745" target="_blank" rel="noopener noreferrer"><img src="https://trendshift.io/api/badge/trendshift/repositories/396745/daily?language=Rust" alt="EL4CTEO/rust-blender-mcp: #4 Rust repository of the day on Trendshift" width="250" height="55"></a>
</p>

<p align="center">
  <a href="https://github.com/EL4CTEO/rust-blender-mcp/actions/workflows/ci.yml"><img src="https://github.com/EL4CTEO/rust-blender-mcp/actions/workflows/ci.yml/badge.svg" alt="ci"></a>
  <a href="https://crates.io/crates/rust-blender-mcp"><img src="https://img.shields.io/crates/v/rust-blender-mcp?color=ce412b" alt="crates.io"></a>
  <a href="https://www.npmjs.com/package/@el4cteo/rust-blender-mcp"><img src="https://img.shields.io/npm/v/%40el4cteo%2Frust-blender-mcp?color=ce412b" alt="npm"></a>
  <img src="https://img.shields.io/badge/Blender-4.2%2B-265787" alt="Blender 4.2+">
  <img src="https://img.shields.io/badge/license-Apache--2.0-blue" alt="Apache-2.0">
</p>

- **21 typed tools** for modelling, materials, UVs, baking, animation, rendering and export, so the model rarely has to write Python. `batch` runs up to 200 of them in one round trip, all or nothing.
- **Every change is a transaction**: one undo step, a diff of the scene in the reply, and a rollback if it fails.
- **It renders**: any pass, several cameras or saved viewpoints into one folder, in the background with progress and cancel, and every output checked before it counts.
- **It can see**: one image with labelled angles, the camera, the viewport, wireframe, clay, face orientation, material or UV diagnostics, a zoomed crop, a texture, or a difference between two images.
- **Safe by default**: Python runs under a guarded policy, or not at all with `--exec off`.
- Windows, Linux and macOS. Blender 4.2 or newer.

## Speed

<p align="center"><img src="https://raw.githubusercontent.com/EL4CTEO/rust-blender-mcp/main/docs/speed.gif" width="760" alt="Startup 19 ms against 1.0 s, a line of Python 1.3 ms against 53 ms, reading the scene 0.25 ms against 53 ms, a viewport screenshot 50 ms against 424 ms, 100 objects built in 440 ms against 5.5 s, 100 cubes in one batch 246 ms against 540 ms as typed calls"></p>

Measured against [mcp-for-blender](https://github.com/ahujasid/mcp-for-blender) 2.4.1 with both servers on the same Blender 5.3 (Windows 11). Reproduce it with [`docs/bench.mjs`](docs/bench.mjs); the chart is drawn by [`docs/speed_chart.py`](docs/speed_chart.py). Startup, scripts, scene reads and building were re-measured for this release on a headless Blender; the screenshot and Python server rows are from the earlier run.

## Install

Rust Blender MCP works best with the latest stable Blender release.

```sh
npm install -g @el4cteo/rust-blender-mcp   # or: cargo install rust-blender-mcp
rust-blender-mcp install                   # adds the extension to Blender
claude mcp add --scope user blender -- rust-blender-mcp
```

`cargo install` builds the server only: on first use it downloads the bridge of the same version from the GitHub release and loads it only if its SHA-256 matches.

Sketchfab and Poly Pizza need your own key: add it in Blender under **MCP > Model Libraries** (sidebar, **N**). Poly Haven needs none.

Any other client: `{"mcpServers": {"blender": {"command": "rust-blender-mcp"}}}`.

Open Blender and ask for something. `rust-blender-mcp doctor` checks the whole chain.
In Blender, open the 3D Viewport sidebar with **N** and select **MCP** to see
the bridge status, connected clients, and Blender PID.

## Tools

| | |
|---|---|
| See | `scene` `inspect` (datablocks, the Blender API, mesh data) `look` `measure` (distances, rays, sections and mesh checks) |
| Build | `object` `modifier` `mesh_edit` (and raw geometry) `set` |
| Shade | `material` `nodes` `uv` `bake` `assets` (Poly Haven, Sketchfab, Poly Pizza) |
| Animate and render | `animate` `stage` `render` |
| Files and sessions | `file` (open, save, export, import, validate) `undo` `session` |
| Anything else | `exec` (Python, as a transaction) `batch` (many calls, one undo step) |

Also four prompts (`game_asset`, `product_render`, `print_ready`, `review_scene`) and three resources (`blender://scene`, `blender://file`, `blender://instances`).

## Options

| Flag | Env | |
|---|---|---|
| `--exec off\|guarded\|full` | `BMCP_EXEC` | What scripts may do (default `guarded`) |
| `--read-only` | `BMCP_READ_ONLY` | Refuse anything that changes the scene or writes files |
| `--blender <path>` | `BLENDER_PATH` | Blender executable to use |
| `--pid <n>` | | Talk only to this Blender process |
| `--factory-startup` | `BMCP_FACTORY_STARTUP` | Start the Blenders this server launches without user add-ons or startup file |
| `--connect <host:port>` | `BMCP_CONNECT` | Talk to a remote bridge over TCP instead of local instances |
| `--token <token>` | `BMCP_TOKEN` | Token of that remote bridge (the `token` field of its instance file) |
| `--tcp-listen <host:port>` | `BMCP_TCP_LISTEN` | Make launched Blenders also listen on TCP (port 0 picks a free one) |
| `--http <host:port>` | `BMCP_HTTP_LISTEN` | Also expose MCP Streamable HTTP on this address while serving stdio |
| `--http-token <token>` | `BMCP_HTTP_TOKEN` | Bearer token required on HTTP `/mcp` requests (`Authorization: Bearer` or `X-Auth-Token`) |
| `--allow-non-loopback` | | Allow binding the HTTP server beyond loopback and disable loopback-only `Host`/`Origin` checks |
| `--sketchfab-token <token>` | `BMCP_SKETCHFAB_TOKEN` | [Sketchfab API token](https://sketchfab.com/settings/password), to import Sketchfab models (search works without it) |
| `--polypizza-key <key>` | `BMCP_POLYPIZZA_KEY` | [Poly Pizza API key](https://poly.pizza/settings/api), to search and import Poly Pizza models |

### Localhost HTTP (Streamable HTTP)

To expose the MCP server to HTTP-based MCP clients or sandboxed environments (such as the Gemini app) that cannot spawn stdio servers or open local named pipes/sockets, run the built-in Streamable HTTP transport powered by `rmcp`:

```sh
rust-blender-mcp http                                   # standalone on http://127.0.0.1:8765/mcp
rust-blender-mcp http --listen 127.0.0.1:9910           # custom loopback port
rust-blender-mcp http --http-token <secret>             # require Authorization: Bearer <secret> or X-Auth-Token
rust-blender-mcp --http 127.0.0.1:8765                  # serve stdio and Streamable HTTP together
```

- `GET /` and `GET /health` return server status and running Blender instance count.
- `POST /mcp`, `GET /mcp` (SSE), and `DELETE /mcp` implement MCP Streamable HTTP sessions via `Mcp-Session-Id`.
- Non-loopback bind addresses and non-loopback `Host`/`Origin` headers are rejected unless `--allow-non-loopback` is passed.
- Clients that cannot send headers (such as the Gemini app) can use the URL as it is: the listener takes no token unless `--http-token` is given. It binds to loopback only and checks `Host` and `Origin`.
- Set `BMCP_HTTP_AUTOSTART=1` before starting Blender to have it start a local HTTP listener pinned to its own PID (`http://127.0.0.1:8765/mcp`, or a free loopback port if that one is busy). **N → MCP → Details** then shows the URL with a copy button. It is off by default.

### Remote Blender

The bridge only listens on a local socket unless Blender starts with `BMCP_TCP_LISTEN` set, e.g. `BMCP_TCP_LISTEN=127.0.0.1:19876 blender`. It then also accepts TCP connections with the same framing and token handshake, and writes the bound address (`tcp`) next to the `token` in its instance file (`rust-blender-mcp instances` shows it). Keep it on a loopback address and reach it through an SSH tunnel: the token is the only protection and travels unencrypted.

```sh
ssh -N -L 19876:127.0.0.1:19876 render-box &
rust-blender-mcp --connect 127.0.0.1:19876 --token <token from the instance file>
```

## Build

```sh
cargo build --release
cargo test
cargo test --release -p rust-blender-mcp --test e2e -- --ignored   # needs Blender
```

## Star history

<a href="https://star-history.com/#EL4CTEO/rust-blender-mcp&Date">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/svg?repos=EL4CTEO/rust-blender-mcp&type=Date&theme=dark">
    <source media="(prefers-color-scheme: light)" srcset="https://api.star-history.com/svg?repos=EL4CTEO/rust-blender-mcp&type=Date">
    <img alt="Star history chart" src="https://api.star-history.com/svg?repos=EL4CTEO/rust-blender-mcp&type=Date" width="600">
  </picture>
</a>

## License

Apache-2.0. Not affiliated with the Blender Foundation; Blender is a trademark of the Blender Foundation.
