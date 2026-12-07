<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/EL4CTEO/rust-blender-mcp/main/docs/wordmark.png">
    <source media="(prefers-color-scheme: light)" srcset="https://raw.githubusercontent.com/EL4CTEO/rust-blender-mcp/main/docs/wordmark-light.png">
    <img src="https://raw.githubusercontent.com/EL4CTEO/rust-blender-mcp/main/docs/wordmark.png" alt="rust-blender-mcp" width="520">
  </picture>
</p>

<p align="center"><b>Blender MCP, in Rust. 20x faster tool calls.</b></p>

<p align="center">
  <a href="https://github.com/EL4CTEO/rust-blender-mcp/actions/workflows/ci.yml"><img src="https://github.com/EL4CTEO/rust-blender-mcp/actions/workflows/ci.yml/badge.svg" alt="ci"></a>
  <a href="https://crates.io/crates/rust-blender-mcp"><img src="https://img.shields.io/crates/v/rust-blender-mcp?color=ce412b" alt="crates.io"></a>
  <a href="https://www.npmjs.com/package/@el4cteo/rust-blender-mcp"><img src="https://img.shields.io/npm/v/%40el4cteo%2Frust-blender-mcp?color=ce412b" alt="npm"></a>
  <img src="https://img.shields.io/badge/Blender-4.2%2B-265787" alt="Blender 4.2+">
  <img src="https://img.shields.io/badge/license-Apache--2.0-blue" alt="Apache-2.0">
</p>

- **26 typed tools** for modelling, materials, UVs, baking, animation, rendering and export, so the model rarely has to write Python.
- **Every change is a transaction**: one undo step, a diff of the scene in the reply, and a rollback if it fails.
- **It can see**: one image with labelled angles, the camera, the viewport, wireframe, or a texture.
- **Safe by default**: Python runs under a guarded policy, or not at all with `--exec off`.
- Windows, Linux and macOS. Blender 4.2 or newer.

## Speed

<p align="center"><img src="https://raw.githubusercontent.com/EL4CTEO/rust-blender-mcp/main/docs/speed.gif" width="760" alt="Startup 15 ms against 1.0 s, a line of Python 2.6 ms against 53 ms, reading the scene 0.3 ms against 53 ms, a viewport screenshot 50 ms against 424 ms"></p>

Measured against [mcp-for-blender](https://github.com/ahujasid/mcp-for-blender) 2.4.1 with both servers on the same Blender 5.3 (Windows 11). Reproduce it with [`docs/bench.mjs`](docs/bench.mjs).

## Install

Rust Blender MCP works best with the latest stable Blender release.

```sh
npm install -g @el4cteo/rust-blender-mcp   # or: cargo install rust-blender-mcp
rust-blender-mcp install                   # adds the extension to Blender
claude mcp add --scope user blender -- rust-blender-mcp
```

Any other client: `{"mcpServers": {"blender": {"command": "rust-blender-mcp"}}}`.

Open Blender and ask for something. `rust-blender-mcp doctor` checks the whole chain.
In Blender, open the 3D Viewport sidebar with **N** and select **MCP** to see
the bridge status, connected clients, and Blender PID.

## Tools

| | |
|---|---|
| See | `scene` `inspect` `look` `measure` `check` `docs` |
| Build | `object` `modifier` `mesh_edit` `mesh_get` `mesh_set` `set` |
| Shade | `material` `nodes` `uv` `bake` `assets` (Poly Haven) |
| Animate and render | `animate` `stage` `render` |
| Files | `export` `import` `file` `undo` `session` |
| Anything else | `exec` (Python, as a transaction) |

Also four prompts (`game_asset`, `product_render`, `print_ready`, `review_scene`) and three resources (`blender://scene`, `blender://file`, `blender://instances`).

## Options

| Flag | Env | |
|---|---|---|
| `--exec off\|guarded\|full` | `BMCP_EXEC` | What scripts may do (default `guarded`) |
| `--read-only` | `BMCP_READ_ONLY` | Refuse anything that changes the scene or writes files |
| `--blender <path>` | `BLENDER_PATH` | Blender executable to use |
| `--pid <n>` | | Talk only to this Blender process |
| `--connect <host:port>` | `BMCP_CONNECT` | Talk to a remote bridge over TCP instead of local instances |
| `--token <token>` | `BMCP_TOKEN` | Token of that remote bridge (the `token` field of its instance file) |
| `--tcp-listen <host:port>` | `BMCP_TCP_LISTEN` | Make launched Blenders also listen on TCP (port 0 picks a free one) |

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

## License

Apache-2.0. Not affiliated with the Blender Foundation; Blender is a trademark of the Blender Foundation.
