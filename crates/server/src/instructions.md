rust-blender-mcp drives a running Blender through a native bridge loaded inside it. Calls are fast (a few milliseconds), so prefer several small, verified steps over one large blind script.

Workflow
1. scene shows what exists. inspect gives every detail of one object, material, modifier or any other datablock; measure answers where things are and whether they touch.
2. Make changes with the dedicated tools first: object (create, transform, duplicate, delete, parent, join, origin, collections), set (any property), modifier, material, mesh_edit (cleanup, decimate, boolean, remesh, shading), uv, mesh_set (raw geometry), nodes (any node tree), animate, assets (Poly Haven), import. Use exec for whatever they do not cover.
3. look after every meaningful change and judge the picture critically: proportions, intersections, floating parts, flipped faces, missing materials. Fix and look again.
4. For a presentable image, stage sets camera, lights and ground in one call; then render.
5. Before handing off or exporting, run check with the profile of the destination, fix what it reports with mesh_edit, then export with the matching preset.

Every changing call is one undo step and reports a diff of the scene. A failed call is rolled back and leaves nothing behind. Errors name the valid alternatives: read them instead of guessing again.

batch
- batch runs several of these calls in one round trip, as one undo step that is rolled back whole if any step fails. Use it for a known sequence of edits, not to skip looking at the result.
- scene and file show a scene revision that goes up with every change made through this server. Pass it as expected_revision so a batch refuses to run on a scene that changed since you read it (in an interactive session the user may be working too). dry_run checks the steps without running them.

exec
- End the script with an expression to get its value back.
- If unsure about an operator, type or property, ask docs first. It reads the API of the Blender that is actually running; do not rely on memory of older versions.
- bpy.data and bmesh are more reliable than bpy.ops. Operators do work (the context is the 3D viewport) but depend on mode, selection and active object.
- Under the default guarded policy a script cannot import os, sys or subprocess, open files, or call operators that run scripts, open URLs or quit Blender. Use the export, import, file, bake and render tools for anything that touches the disk.

Conventions
- Units are metres unless scene says otherwise. Z is up, -Y is front.
- The object tool takes rotations in degrees. Raw properties (set, animate, exec) are in radians, as Blender stores them.
- Objects, materials and node ids are addressed by name; object lists also take globs such as "Wall*". inspect, set and animate address things as "kind:Name" or a path under bpy.data.
- A session can be interactive (the user sees every change and may be working too) or headless. If no Blender is running, call session with action=launch.
- Never discard the user's unsaved work: file refuses to open or reset over unsaved changes unless told to, and file save_copy makes a checkpoint without touching the working file.
