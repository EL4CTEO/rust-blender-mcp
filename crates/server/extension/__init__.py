"""Blender MCP (Rust): loader for the native bridge.

Blender can only load add-ons written in Python, so this file exists to hand
control to the Rust module next to it. Everything else lives in bmcp_bridge.
"""

import datetime
import importlib
import os
import sys

import bpy

_bridge = None

_MAX_VISIBLE_LOGS = 20
_STATUS_ICONS = {
    "ok": "CHECKMARK",
    "cancelled": "CANCEL",
    "denied": "LOCKED",
    "error": "ERROR",
}


def _format_time(ts_ms):
    try:
        return datetime.datetime.fromtimestamp(ts_ms / 1000.0).strftime("%H:%M:%S")
    except (OSError, OverflowError, ValueError):
        return "--:--:--"


def _format_duration(ms):
    if ms < 1000:
        return f"{ms}ms"
    if ms < 60_000:
        return f"{ms / 1000.0:.1f}s"
    minutes, rem = divmod(ms, 60_000)
    return f"{minutes}m{rem // 1000:02d}s"


def _format_log_line(entry):
    ts = _format_time(entry["timestamp_ms"])
    line = f"{ts} [{entry['status']}] {entry['tool']}"
    detail = entry.get("detail")
    if detail:
        line += f" ({detail})"
    line += f"  {_format_duration(entry['duration_ms'])}"
    error = entry.get("error")
    if error:
        line += f" -- {error}"
    return line


class BMCP_OT_copy_pid(bpy.types.Operator):
    bl_idname = "bmcp.copy_pid"
    bl_label = "Copy PID"
    bl_description = "Copy this Blender process ID for session selection or --pid"

    def execute(self, context):
        context.window_manager.clipboard = str(os.getpid())
        self.report({"INFO"}, "Copied Blender PID")
        return {"FINISHED"}


# Libraries that need a key: id, name, page that gives it.
_LIBRARIES = (
    ("sketchfab", "Sketchfab", "https://sketchfab.com/settings/password"),
    ("polypizza", "Poly Pizza", "https://poly.pizza/settings/api"),
)


def _redraw(context):
    redrew = False
    wms = getattr(getattr(bpy, "data", None), "window_managers", ())
    for wm in wms:
        for window in wm.windows:
            screen = window.screen
            if not screen:
                continue
            for area in screen.areas:
                if area.type == "VIEW_3D":
                    for region in area.regions:
                        if region.type == "UI":
                            region.tag_redraw()
                            redrew = True
    if not redrew and context.screen:
        for area in context.screen.areas:
            area.tag_redraw()


class BMCP_OT_clear_logs(bpy.types.Operator):
    bl_idname = "bmcp.clear_logs"
    bl_label = "Clear Logs"
    bl_description = "Clear recent MCP invocation logs"
    bl_options = {"INTERNAL"}

    def execute(self, context):
        if _bridge and hasattr(_bridge, "clear_logs"):
            _bridge.clear_logs()
            _redraw(context)
        return {"FINISHED"}


class BMCP_OT_copy_logs(bpy.types.Operator):
    bl_idname = "bmcp.copy_logs"
    bl_label = "Copy Logs"
    bl_description = "Copy recent MCP invocation logs to the clipboard"
    bl_options = {"INTERNAL"}

    def execute(self, context):
        entries = _bridge.recent_logs() if _bridge and hasattr(_bridge, "recent_logs") else []
        text = "\n".join(_format_log_line(entry) for entry in entries)
        context.window_manager.clipboard = text
        self.report({"INFO"}, f"Copied {len(entries)} log entry(s)")
        return {"FINISHED"}


class BMCP_OT_set_key(bpy.types.Operator):
    bl_idname = "bmcp.set_key"
    bl_label = "Save API Key"
    bl_description = "Save the API key of this model library"
    bl_options = {"INTERNAL"}

    library: bpy.props.StringProperty(options={"HIDDEN", "SKIP_SAVE"})
    key: bpy.props.StringProperty(name="Key", subtype="PASSWORD", options={"SKIP_SAVE"})

    def invoke(self, context, event):
        return context.window_manager.invoke_props_dialog(self, width=340)

    def draw(self, context):
        layout = self.layout
        for library, name, url in _LIBRARIES:
            if library == self.library:
                layout.label(text=f"Paste your {name} key")
                layout.prop(self, "key", text="")
                layout.operator("wm.url_open", text="Where do I find it?", icon="URL").url = url

    def execute(self, context):
        if not self.key.strip():
            self.report({"WARNING"}, "No key entered")
            return {"CANCELLED"}
        _bridge.save_key(self.library, self.key)
        self.key = ""
        _redraw(context)
        self.report({"INFO"}, "Key saved")
        return {"FINISHED"}


class BMCP_OT_remove_key(bpy.types.Operator):
    bl_idname = "bmcp.remove_key"
    bl_label = "Remove API Key"
    bl_description = "Forget the saved key of this model library"
    bl_options = {"INTERNAL"}

    library: bpy.props.StringProperty(options={"HIDDEN", "SKIP_SAVE"})

    def invoke(self, context, event):
        return context.window_manager.invoke_confirm(self, event)

    def execute(self, context):
        _bridge.save_key(self.library, "")
        _redraw(context)
        return {"FINISHED"}


class _Panel:
    bl_space_type = "VIEW_3D"
    bl_region_type = "UI"
    bl_category = "MCP"


class BMCP_PT_status(_Panel, bpy.types.Panel):
    bl_label = "Rust Blender MCP"

    def draw(self, context):
        people = _bridge.connection_count() if _bridge else None
        box = self.layout.box()
        title = box.row()
        title.alert = people is None
        if people is None:
            title.label(text="Stopped", icon="ERROR")
            box.label(text="Turn the extension off and on.")
        elif people == 0:
            title.label(text="Waiting for your AI app", icon="UNLINKED")
            box.label(text="Open it and ask for something.")
        else:
            title.label(text="Connected", icon="CHECKMARK")
            if people > 1:
                box.label(text=f"{people} apps connected")


class BMCP_PT_logs(_Panel, bpy.types.Panel):
    bl_label = "Recent Invocations"
    bl_parent_id = "BMCP_PT_status"

    @classmethod
    def poll(cls, context):
        return _bridge is not None and hasattr(_bridge, "recent_logs")

    def draw(self, context):
        layout = self.layout
        entries = _bridge.recent_logs()
        header = layout.row(align=True)
        if not entries:
            header.label(text="No invocations yet")
            return
        header.label(text=f"{len(entries)} recent")
        buttons = header.row(align=True)
        buttons.alignment = "RIGHT"
        buttons.operator("bmcp.copy_logs", text="", icon="COPYDOWN")
        buttons.operator("bmcp.clear_logs", text="", icon="TRASH")

        box = layout.box()
        col = box.column(align=True)
        for entry in entries[:_MAX_VISIBLE_LOGS]:
            status = entry["status"]
            row = col.row(align=True)
            row.scale_y = 0.85
            row.alert = status != "ok"
            ts = _format_time(entry["timestamp_ms"])
            label = f"{ts}  {entry['tool']}"
            detail = entry.get("detail")
            if detail:
                label += f" \u00b7 {detail}"
            row.label(text=label, icon=_STATUS_ICONS.get(status, "INFO"))
            dur = row.row(align=True)
            dur.alignment = "RIGHT"
            dur.label(text=_format_duration(entry["duration_ms"]))
            error = entry.get("error")
            if error:
                err_row = col.row(align=True)
                err_row.scale_y = 0.8
                err_row.alert = True
                err_row.label(text=f"    {error}")

        if len(entries) > _MAX_VISIBLE_LOGS:
            layout.label(text=f"Showing {_MAX_VISIBLE_LOGS} of {len(entries)} (Copy for all)")


class BMCP_PT_libraries(_Panel, bpy.types.Panel):
    bl_label = "Model Libraries"
    bl_parent_id = "BMCP_PT_status"

    @classmethod
    def poll(cls, context):
        return _bridge is not None

    def draw(self, context):
        column = self.layout.column()
        row = column.row()
        row.label(text="Poly Haven", icon="CHECKMARK")
        ready = row.row()
        ready.alignment = "RIGHT"
        ready.label(text="Free")
        for (library, name, _), saved in zip(_LIBRARIES, _bridge.saved_keys()):
            row = column.row(align=True)
            row.label(text=name, icon="CHECKMARK" if saved else "LOCKED")
            buttons = row.row(align=True)
            buttons.alignment = "RIGHT"
            buttons.operator("bmcp.set_key", text="Change" if saved else "Add Key").library = library
            if saved:
                buttons.operator("bmcp.remove_key", text="", icon="X").library = library


class BMCP_PT_details(_Panel, bpy.types.Panel):
    bl_label = "Details"
    bl_parent_id = "BMCP_PT_status"
    bl_options = {"DEFAULT_CLOSED"}

    def draw(self, context):
        layout = self.layout
        row = layout.row()
        row.label(text=f"Process ID  {os.getpid()}")
        row.operator("bmcp.copy_pid", text="", icon="COPYDOWN")
        if _bridge:
            layout.label(text=f"Version  {_bridge.__version__}")
        guide = layout.operator("wm.url_open", text="Setup Guide", icon="HELP")
        guide.url = "https://github.com/EL4CTEO/rust-blender-mcp#install"


_classes = (
    BMCP_OT_copy_pid,
    BMCP_OT_clear_logs,
    BMCP_OT_copy_logs,
    BMCP_OT_set_key,
    BMCP_OT_remove_key,
    BMCP_PT_status,
    BMCP_PT_logs,
    BMCP_PT_libraries,
    BMCP_PT_details,
)


def register():
    global _bridge
    for cls in _classes:
        bpy.utils.register_class(cls)
    # A background Blender (renders, the extension installer) has no event
    # loop to serve from, and must not hold the native module open: the
    # server injects and drives its own bridge there.
    if not bpy.app.background:
        _bridge = importlib.import_module(".bmcp_bridge", __package__)
        _bridge.start()
        if _bridge.connection_count() is None:
            for name, mod in list(sys.modules.items()):
                if (
                    name.endswith("bmcp_bridge")
                    and mod is not _bridge
                    and hasattr(mod, "connection_count")
                    and mod.connection_count() is not None
                ):
                    _bridge = mod
                    break


def unregister():
    global _bridge
    if _bridge is not None:
        _bridge.stop()
        _bridge = None
    for cls in reversed(_classes):
        bpy.utils.unregister_class(cls)
