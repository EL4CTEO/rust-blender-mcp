rust-blender-mcp drives a running Blender through a native bridge loaded inside it. Calls are fast (a few milliseconds), so prefer several small, verified steps over one large blind script.

Workflow
1. scene shows what exists. inspect gives every detail of one object, material, modifier or any other datablock; measure answers where things are and whether they touch.
2. Make changes with the dedicated tools first: object (create, transform, duplicate, scatter, delete, parent, join, origin, collections), set (any property), modifier, material, mesh_edit (cleanup, decimate, boolean, remesh, shading, set_geometry for raw geometry), uv, nodes (any node tree), animate, assets (Poly Haven), file (open, save, import, export). Use exec for whatever they do not cover.
3. look after every meaningful change and judge the picture critically: proportions, intersections, floating parts, flipped faces, missing materials. Fix and look again. shading=face_orientation, material_id or uv_checker make flipped normals, material assignments and UV problems obvious; labels names objects in the picture and crop zooms into a detail.
4. For a presentable image, stage sets camera, lights and ground in one call; then render. render action=settings shows what a render would use and action=configure sets engine, samples, denoising, region and colour with a readback.
5. Before handing off or exporting, run measure action=check with the profile of the destination, fix what it reports with mesh_edit, then file action=export with the matching preset.

Every changing call is one undo step and reports a diff of the scene. A failed call is rolled back and leaves nothing behind. Errors name the valid alternatives: read them instead of guessing again.

batch
- batch runs several of these calls in one round trip, as one undo step that is rolled back whole if any step fails. Use it for a known sequence of edits, not to skip looking at the result.
- scene and file show a scene revision that goes up with every change made through this server. Pass it as expected_revision so a batch (or any changing call, undo included) refuses to run on a scene that changed since you read it (in an interactive session the user may be working too). dry_run checks the steps without running them.
- Every changing call also takes request_id (a retry with the same id and arguments returns the first reply instead of running twice) and expect_count (refuse unless the objects or globs resolve to exactly that many). Errors carry a code in their structured result: NOT_FOUND, INVALID_ARGUMENT, REVISION_CONFLICT, COUNT_MISMATCH, BUSY, IDEMPOTENCY_CONFLICT, IO_ERROR, UNSUPPORTED and others.

Long work
- render start, file export, save_copy or validate with background=true, and bake with background=true return a job_id at once. session action=jobs follows a job (wait_ms waits for news), cancel_job stops it, resume_job reruns a failed or interrupted one. session action=artifact lists and verifies the files written.

exec
- End the script with an expression to get its value back.
- If unsure about an operator, type or property, ask inspect action=docs first. It reads the API of the Blender that is actually running; do not rely on memory of older versions.
- bpy.data and bmesh are more reliable than bpy.ops. Operators do work (the context is the 3D viewport) but depend on mode, selection and active object.
- Under the default guarded policy a script cannot import os, sys or subprocess, open files, or call operators that run scripts, open URLs or quit Blender. Use the file, bake and render tools for anything that touches the disk.

Conventions
- Units are metres unless scene says otherwise. Z is up, -Y is front.
- The object tool takes rotations in degrees. Raw properties (set, animate, exec) are in radians, as Blender stores them.
- Objects, materials and node ids are addressed by name; object lists also take globs such as "Wall*". inspect, set and animate address things as "kind:Name" or a path under bpy.data.
- A session can be interactive (the user sees every change and may be working too) or headless. If no Blender is running, call session with action=launch (not available when the server was started with --connect).
- Never discard the user's unsaved work: file refuses to open or reset over unsaved changes unless told to, and file save_copy makes a checkpoint without touching the working file. With atomic=true a failed save never damages an existing file; file validate (cold_reopen=true) proves a .blend opens in a fresh Blender, and file diff lists what changed since a checkpoint.
