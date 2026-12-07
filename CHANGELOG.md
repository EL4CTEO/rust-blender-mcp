# Changelog

## Unreleased

- `scene` manages view layers with `view_layer_action`: list them with their material override and per-collection exclude, holdout and indirect-only flags; create, activate or delete one; set a material override or collection flags. Only `list` is read-only.
- `stage` saves named viewpoints in the .blend with `viewpoint_action`: the scene camera's pose, lens, sensor, shift, clipping, depth of field, render resolution and colour management. `load` restores all of them in one call. `list` and `delete` manage them.
- `file` takes `atomic=true` on `save_as` and `save_copy`. The file is written to a temporary path, checked for a .blend header and a non-zero size, and renamed into place. A failed save leaves an existing file untouched.
- `file action=validate` reports a .blend's size, header and SHA-256 without changing anything. With `cold_reopen=true` it opens the file in a separate factory-default background Blender, with auto-run scripts off. It then reports object counts, the active camera, the render engine and missing images.
- Structured data from the bridge is returned to MCP clients as `structuredContent` by every tool.

## 0.2.3

- Render previews work with output formats such as BMP and OpenEXR. Preview encoding restores the scene's output settings.
- Render replies include structured canvas, crop, preview dimensions and frame metadata. Still renders report the resolved file path and size when the bridge observes a new or updated output.
- Render calls restore the original frame and subframe. An animation that stops early reports how many frames finished.

## 0.2.2

- The MCP sidebar in Blender shows the bridge status, client count, version and process ID. Copy the PID or open the setup guide from the panel.
- The extension ZIP passes Blender's manifest validator, which rejected the previous tagline.
- Baked textures return preview images on Blender 4.2.
- Object-name globs work in exports. A failed export restores the active object and selection.
- Preview sheets decode one tile at a time and compose at preview scale. Animation renders stream frame ranges and restore the output path once. Wildcard matching avoids recursive backtracking.
- Cancelling a request keeps the connection usable and targets the correct Blender job. Closing a session waits for the owned headless process to exit, and `--pid` keeps the server on the selected instance.
- Invalid script timeouts return an argument error. A successful rollback in headless mode preserves the previous unsaved-changes state.
- File commands report Blender operator failures and the CLI returns a failing exit status when a raw call fails.

## 0.2.1

Faster, measured with `docs/bench.mjs`.

- A call no longer waits for Blender's event loop between requests: reading the scene went from 5.7 ms to 0.3 ms, a line of Python from 6.7 ms to 2.6 ms.
- The bridge stays responsive for ten minutes after the last call instead of slowing down after two seconds.
- `look` draws its solid, wireframe and x-ray views offscreen when Blender has a window: four views of a 250-object scene went from 2.0 s to 0.18 s. These views now follow viewport visibility.
- Images leave Blender as JPEG and are passed through without re-encoding.
- `look` targets accept globs.
- `install` no longer refuses to run after a Blender that was killed; `launch` connects when the extension is already installed.
- `BMCP_PROFILE=1` in Blender's environment adds a timing line to every reply.

## 0.2.0

First public release.

- 26 tools: scene, inspect, set, docs, look, measure, check, object, modifier, material, nodes, mesh_get, mesh_set, mesh_edit, uv, bake, animate, stage, render, assets, export, import, file, undo, exec, session.
- Prompts (`game_asset`, `product_render`, `print_ready`, `review_scene`) and resources (`blender://scene`, `blender://file`, `blender://instances`).
- Windows, Linux and macOS.
- Install with npm or cargo; the server fetches the Blender bridge of its version when it is not shipped next to it.
