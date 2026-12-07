//! Operation arguments. These structs are both the wire format and, with the
//! "schema" feature, the JSON Schema the MCP server advertises: the doc
//! comments below are what the model reads.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Op {
    Ping,
    Shutdown,
    Exec(ExecArgs),
    Scene(SceneArgs),
    Inspect(InspectArgs),
    Docs(DocsArgs),
    Look(LookArgs),
    Render(RenderArgs),
    MeshGet(MeshGetArgs),
    MeshSet(MeshSetArgs),
    Check(CheckArgs),
    Nodes(NodesArgs),
    Export(ExportArgs),
    Import(ImportArgs),
    File(FileArgs),
    Undo(UndoArgs),
    Asset(AssetArgs),
    Object(ObjectArgs),
    Set(SetArgs),
    Modifier(ModifierArgs),
    Material(MaterialArgs),
    MeshEdit(MeshEditArgs),
    Uv(UvArgs),
    Bake(BakeArgs),
    Animate(AnimateArgs),
    Stage(StageArgs),
    Measure(MeasureArgs),
    Batch(BatchArgs),
}

impl Op {
    pub fn name(&self) -> &'static str {
        match self {
            Op::Ping => "ping",
            Op::Shutdown => "shutdown",
            Op::Exec(_) => "exec",
            Op::Scene(_) => "scene",
            Op::Inspect(_) => "inspect",
            Op::Docs(_) => "docs",
            Op::Look(_) => "look",
            Op::Render(_) => "render",
            Op::MeshGet(_) => "mesh_get",
            Op::MeshSet(_) => "mesh_set",
            Op::Check(_) => "check",
            Op::Nodes(_) => "nodes",
            Op::Export(_) => "export",
            Op::Import(_) => "import",
            Op::File(_) => "file",
            Op::Undo(_) => "undo",
            Op::Asset(_) => "asset",
            Op::Object(_) => "object",
            Op::Set(_) => "set",
            Op::Modifier(_) => "modifier",
            Op::Material(_) => "material",
            Op::MeshEdit(_) => "mesh_edit",
            Op::Uv(_) => "uv",
            Op::Bake(_) => "bake",
            Op::Animate(_) => "animate",
            Op::Stage(_) => "stage",
            Op::Measure(_) => "measure",
            Op::Batch(_) => "batch",
        }
    }

    /// True when the operation can change the scene or write to disk.
    pub fn mutates(&self) -> bool {
        match self {
            Op::Ping | Op::Shutdown | Op::Scene(_) | Op::Inspect(_) | Op::Docs(_) | Op::Look(_) => {
                false
            }
            Op::MeshGet(_) | Op::Check(_) | Op::Measure(_) => false,
            Op::Material(a) => !matches!(a.action, MaterialAction::List),
            Op::Animate(a) => !matches!(a.action, AnimateAction::Get),
            Op::Object(_)
            | Op::Set(_)
            | Op::Modifier(_)
            | Op::MeshEdit(_)
            | Op::Uv(_)
            | Op::Bake(_)
            | Op::Stage(_) => true,
            Op::Exec(a) => !a.read_only,
            Op::Nodes(a) => matches!(a.action, NodesAction::Apply),
            Op::File(a) => !matches!(a.action, FileAction::Info),
            // A step that does not parse is rejected before anything runs,
            // but count it as a change so read-only mode never lets it through.
            Op::Batch(a) => {
                !a.dry_run
                    && a.steps.iter().any(|s| match s.to_op() {
                        Ok(op) => op.mutates(),
                        Err(_) => true,
                    })
            }
            Op::Render(_)
            | Op::MeshSet(_)
            | Op::Export(_)
            | Op::Import(_)
            | Op::Undo(_)
            | Op::Asset(_) => true,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ExecArgs {
    /// Python source. bpy, bmesh, mathutils, math, Vector, Matrix, Euler,
    /// Quaternion, Color, C (bpy.context) and D (bpy.data) are predefined.
    /// The value of a trailing expression is returned, like in a REPL.
    pub code: String,
    /// Short name for the undo step, shown in Blender's undo history.
    #[serde(default)]
    pub label: Option<String>,
    /// Set when the script only inspects: skips the undo step and the diff.
    #[serde(default)]
    pub read_only: bool,
    /// Seconds before the script is interrupted (default 300, 0 = no limit).
    #[serde(default)]
    pub timeout_s: Option<f64>,
    /// Maximum characters of output returned (default 8000).
    #[serde(default)]
    pub max_output: Option<usize>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct SceneArgs {
    /// Per-object columns. Any of: loc, rot, scale, dims, geo, mats, mods,
    /// parent, coll, vis, data, anim. Default: loc, dims, geo, mats, mods, parent.
    #[serde(default)]
    pub fields: Vec<String>,
    /// Only objects whose name matches this glob (case-insensitive), e.g. "Wall*".
    #[serde(default)]
    pub name: Option<String>,
    /// Only these object types, e.g. ["MESH", "LIGHT"].
    #[serde(default)]
    pub types: Vec<String>,
    /// Only objects in this collection (children included).
    #[serde(default)]
    pub collection: Option<String>,
    /// Only selected objects.
    #[serde(default)]
    pub selected: bool,
    /// Maximum objects listed (default 100).
    #[serde(default)]
    pub limit: Option<usize>,
    /// Objects to skip, for paging.
    #[serde(default)]
    pub offset: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct InspectArgs {
    /// What to inspect. Either "kind:Name" (object, mesh, material, world,
    /// collection, image, node_group, action, armature, camera, light, curve,
    /// scene, text) or a path under bpy.data such as
    /// objects["Cube"].modifiers["Bevel"]. "scene" alone is the current scene.
    pub target: String,
    /// How many levels of nested structs to expand (default 1, max 3).
    #[serde(default)]
    pub depth: Option<u8>,
    /// Also list properties that still have their default value.
    #[serde(default)]
    pub all: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct DocsArgs {
    /// An operator ("mesh.bevel" or "bpy.ops.mesh.bevel"), a type
    /// ("BevelModifier", "bpy.types.Object"), a type member
    /// ("Object.ray_cast"), or free text to search names and descriptions.
    pub query: String,
    /// Maximum search hits (default 25).
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum LookView {
    /// Several orthographic views around the targets, on one sheet.
    #[default]
    Angles,
    /// Through the scene camera.
    Camera,
    /// What the user's 3D viewport shows (interactive sessions only).
    Viewport,
    /// The scene camera at several frames, on one sheet.
    Frames,
    /// Image datablocks or image files named in targets (textures, bakes,
    /// HDRIs), on one sheet.
    Image,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum Shading {
    /// Flat studio lighting: best for judging shape.
    #[default]
    Solid,
    /// Base colours and textures under flat studio lighting.
    Material,
    /// Scene lights and world, as a final render would look.
    Rendered,
    /// Edges only, to judge topology.
    Wireframe,
    /// Solid with see-through surfaces.
    Xray,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct LookArgs {
    #[serde(default)]
    pub view: LookView,
    /// Objects to frame. Default: everything visible.
    #[serde(default)]
    pub targets: Vec<String>,
    /// Hide everything except the targets while looking.
    #[serde(default)]
    pub isolate: bool,
    /// For view=angles. Any of: front, back, left, right, top, bottom, iso,
    /// iso_back. Default: iso, front, right, top.
    #[serde(default)]
    pub angles: Vec<String>,
    /// For view=frames: the frame numbers to show.
    #[serde(default)]
    pub frames: Vec<i32>,
    #[serde(default)]
    pub shading: Shading,
    /// Pixels per view on its longer side (default 512, max 1536).
    #[serde(default)]
    pub size: Option<u32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct RenderArgs {
    /// CYCLES, BLENDER_EEVEE or BLENDER_WORKBENCH. Default: the scene's engine.
    #[serde(default)]
    pub engine: Option<String>,
    /// Sample count override.
    #[serde(default)]
    pub samples: Option<u32>,
    /// Output size in pixels, [width, height]. Default: the scene's.
    #[serde(default)]
    pub resolution: Option<[u32; 2]>,
    /// Camera object to render from. Default: the scene camera.
    #[serde(default)]
    pub camera: Option<String>,
    /// Frame to render. Default: the current frame.
    #[serde(default)]
    pub frame: Option<i32>,
    /// Render an animation instead: [start, end, step].
    #[serde(default)]
    pub frames: Option<[i32; 3]>,
    /// Where to save. A file for a still, a directory or prefix for an
    /// animation. Default: a temporary file.
    #[serde(default)]
    pub output: Option<String>,
    /// Longer side of the image returned to you (default 1024, 0 = none).
    #[serde(default)]
    pub preview_size: Option<u32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct MeshGetArgs {
    /// Mesh object name.
    pub object: String,
    /// Arrays to return. Any of: verts, faces, edges, normals, uvs. Empty
    /// returns counts and bounds only.
    #[serde(default)]
    pub include: Vec<String>,
    /// Read the mesh with modifiers applied.
    #[serde(default)]
    pub evaluated: bool,
    /// Coordinates in world space instead of object space.
    #[serde(default)]
    pub world: bool,
    /// First element returned, for paging.
    #[serde(default)]
    pub start: usize,
    /// Maximum elements per array (default 500).
    #[serde(default)]
    pub count: Option<usize>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct MeshSetArgs {
    /// Object name. Created if missing; otherwise its geometry is replaced.
    pub object: String,
    /// Vertex positions in object space: [[x, y, z], ...].
    pub verts: Vec<[f32; 3]>,
    /// Faces as lists of vertex indices, counter-clockwise seen from outside.
    #[serde(default)]
    pub faces: Vec<Vec<u32>>,
    /// Loose edges as vertex index pairs. Face edges are derived.
    #[serde(default)]
    pub edges: Vec<[u32; 2]>,
    /// One [u, v] per face corner, in face order.
    #[serde(default)]
    pub uvs: Vec<[f32; 2]>,
    /// Shade smooth instead of flat.
    #[serde(default)]
    pub smooth: bool,
    /// Collection for a new object. Default: the active collection.
    #[serde(default)]
    pub collection: Option<String>,
    /// Material to assign (must exist).
    #[serde(default)]
    pub material: Option<String>,
    /// Object location, for a new object.
    #[serde(default)]
    pub location: Option<[f32; 3]>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum CheckProfile {
    /// Topology and data problems that matter everywhere.
    #[default]
    General,
    /// Real-time engines: triangle budget, UVs, applied transforms, n-gons.
    Game,
    /// 3D printing: watertight, consistent normals, volume, size in mm.
    Print,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct CheckArgs {
    /// Mesh objects to check. Default: all visible meshes.
    #[serde(default)]
    pub objects: Vec<String>,
    #[serde(default)]
    pub profile: CheckProfile,
    /// Check the mesh as exported, with modifiers applied (default true).
    #[serde(default)]
    pub evaluated: Option<bool>,
    /// Triangle budget per object, overriding the profile's.
    #[serde(default)]
    pub max_tris: Option<usize>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum NodesAction {
    /// Dump a node tree in the same format apply accepts.
    #[default]
    Get,
    /// Create or update nodes and links from a spec.
    Apply,
    /// Sockets and properties of one node type (give its type in query).
    Describe,
    /// Find node types by name (give text in query).
    Search,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct NodeDef {
    /// Node name, unique in the tree. An existing node with this name is updated.
    pub id: String,
    /// Node type such as ShaderNodeTexNoise. Required for a new node.
    #[serde(default, rename = "type")]
    pub kind: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
    /// Editor position [x, y]. Laid out automatically when omitted.
    #[serde(default)]
    pub loc: Option<[f32; 2]>,
    /// Node properties, e.g. {"blend_type": "MULTIPLY", "image": "wood.png"}.
    /// Datablocks are referenced by name.
    #[serde(default)]
    pub props: Map<String, Value>,
    /// Values for unlinked inputs, keyed by socket name, identifier or index.
    #[serde(default)]
    pub inputs: Map<String, Value>,
    /// Values for outputs that carry one (Value, RGB nodes).
    #[serde(default)]
    pub outputs: Map<String, Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct SocketDef {
    pub name: String,
    /// INPUT or OUTPUT.
    pub in_out: String,
    /// Socket type such as NodeSocketFloat or NodeSocketGeometry.
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub default: Option<Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct NodeSpec {
    #[serde(default)]
    pub nodes: Vec<NodeDef>,
    /// Each link is [from_node, from_socket, to_node, to_socket]. A socket is
    /// a name, an identifier or an index.
    #[serde(default)]
    pub links: Vec<Vec<Value>>,
    /// Group inputs and outputs, for node groups and geometry node modifiers.
    #[serde(default)]
    pub interface: Vec<SocketDef>,
    /// Names of nodes to delete.
    #[serde(default)]
    pub remove: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct NodesArgs {
    #[serde(default)]
    pub action: NodesAction,
    /// The tree: "material:Name", "world:Name", "group:Name",
    /// "object:Name/modifier:Name" (geometry nodes) or "scene:Name"
    /// (compositor). apply creates the material, group or modifier if missing.
    #[serde(default)]
    pub target: Option<String>,
    /// For apply.
    #[serde(default)]
    pub spec: Option<NodeSpec>,
    /// For apply: remove every existing node first.
    #[serde(default)]
    pub clear: bool,
    /// For describe and search.
    #[serde(default)]
    pub query: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum ExportPreset {
    /// FBX for Unity.
    Unity,
    /// FBX for Unreal Engine.
    Unreal,
    /// GLB for Godot.
    Godot,
    /// GLB for three.js and other web viewers.
    Web,
    /// STL in millimetres for slicers.
    Print,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ExportArgs {
    /// Destination file. The extension picks the format (glb, gltf, fbx, obj,
    /// stl, ply, usd, usdc, usda, usdz, abc) unless a preset does.
    pub path: String,
    /// Object names or globs to export. Default: the whole scene.
    #[serde(default)]
    pub objects: Vec<String>,
    /// Export only the currently selected objects.
    #[serde(default)]
    pub selected: bool,
    #[serde(default)]
    pub preset: Option<ExportPreset>,
    /// Extra keyword arguments for the export operator, overriding the preset.
    #[serde(default)]
    pub options: Map<String, Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ImportArgs {
    /// File to import: glb, gltf, fbx, obj, stl, ply, usd*, abc, svg, or blend
    /// (appends its objects).
    pub path: String,
    /// Extra keyword arguments for the import operator.
    #[serde(default)]
    pub options: Map<String, Value>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum FileAction {
    /// Path, unsaved changes, Blender version, statistics.
    #[default]
    Info,
    Open,
    Save,
    SaveAs,
    /// Write a copy without changing the current file path (a checkpoint).
    SaveCopy,
    /// Start from the default scene.
    New,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct FileArgs {
    #[serde(default)]
    pub action: FileAction,
    /// For open, save_as and save_copy.
    #[serde(default)]
    pub path: Option<String>,
    /// For open and new: proceed even if the current file has unsaved changes.
    #[serde(default)]
    pub discard_changes: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct UndoArgs {
    /// Redo instead of undo.
    #[serde(default)]
    pub redo: bool,
    /// Number of steps (default 1).
    #[serde(default)]
    pub steps: Option<u32>,
}

/// Internal: asks the bridge to bring a downloaded asset into the scene.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AssetArgs {
    /// hdri, texture or model.
    pub kind: String,
    pub name: String,
    /// Local files keyed by role (hdri, diffuse, rough, normal, ...).
    pub files: Map<String, Value>,
    /// For textures: object to assign the new material to.
    #[serde(default)]
    pub object: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ObjectAction {
    /// Add a primitive, light, camera, empty, text, curve or armature (kind).
    #[default]
    Create,
    /// Set location, rotation (degrees) and scale; relative=true adds instead.
    Transform,
    /// Copy objects (with their own data unless linked=true).
    Duplicate,
    Delete,
    /// Parent objects to `parent` keeping their place; parent="" clears it.
    Parent,
    /// Merge objects into the first one.
    Join,
    /// Apply rotation and scale into the data (options: location, rotation, scale).
    Apply,
    /// Move the origin: origin = geometry, bottom, center_of_mass, cursor or [x, y, z].
    Origin,
    /// Move objects into `collection`, created if missing.
    Collection,
    /// Make these the selection, the first one active.
    Select,
    /// Show or hide in viewport and render (visible).
    Visibility,
    Rename,
    /// Convert to mesh with modifiers applied (options.target for another type).
    Convert,
    /// Lower objects until they rest on what is below them (or on Z=0).
    Drop,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ObjectArgs {
    pub action: ObjectAction,
    /// Objects to act on: names or globs such as "Wall*". Not used by create.
    #[serde(default)]
    pub objects: Vec<String>,
    /// For create: cube, plane, circle, sphere, ico_sphere, cylinder, cone,
    /// torus, grid, monkey, empty, camera, point, sun, spot, area, text,
    /// curve, armature.
    #[serde(default)]
    pub kind: Option<String>,
    /// Name for the created, duplicated or renamed object.
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub location: Option<[f64; 3]>,
    /// Euler XYZ in degrees.
    #[serde(default)]
    pub rotation: Option<[f64; 3]>,
    #[serde(default)]
    pub scale: Option<[f64; 3]>,
    /// For transform and duplicate: offsets from the current values
    /// (scale multiplies).
    #[serde(default)]
    pub relative: bool,
    /// For create: options of the add operator (size, radius, depth, vertices,
    /// segments, ...) or properties of the new data (energy, color, lens,
    /// body, ...). For apply and convert: operator options.
    #[serde(default)]
    pub options: Map<String, Value>,
    #[serde(default)]
    pub parent: Option<String>,
    #[serde(default)]
    pub collection: Option<String>,
    /// For create: an existing material to assign.
    #[serde(default)]
    pub material: Option<String>,
    /// For duplicate: share the mesh data instead of copying it.
    #[serde(default)]
    pub linked: bool,
    #[serde(default)]
    pub origin: Option<Value>,
    #[serde(default)]
    pub visible: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct SetArgs {
    /// What to change, addressed like inspect: "kind:Name", "scene", or a
    /// path under bpy.data such as objects["Cube"].modifiers["Bevel"].
    pub target: String,
    /// Property values by name, as inspect shows them. Dotted paths reach
    /// nested structs ("cycles.samples", "render.fps"). Datablocks are given
    /// by name, angles in radians.
    pub values: Map<String, Value>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum ModifierAction {
    #[default]
    Add,
    /// Change properties of an existing modifier.
    Set,
    /// Bake the modifier (or all of them when name is omitted) into the mesh.
    Apply,
    /// Remove the modifier (or all of them when name is omitted).
    Remove,
    /// Move the modifier to position `index` in the stack.
    Move,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ModifierArgs {
    #[serde(default)]
    pub action: ModifierAction,
    /// Objects: names or globs.
    pub objects: Vec<String>,
    /// For add: the modifier type, e.g. BEVEL, SUBSURF, MIRROR, ARRAY,
    /// SOLIDIFY, BOOLEAN, DECIMATE, NODES.
    #[serde(default, rename = "type")]
    pub kind: Option<String>,
    /// Modifier name.
    #[serde(default)]
    pub name: Option<String>,
    /// Modifier properties, e.g. {"width": 0.02, "segments": 3}. Objects and
    /// node groups are given by name.
    #[serde(default)]
    pub props: Map<String, Value>,
    #[serde(default)]
    pub index: Option<usize>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum MaterialAction {
    /// Create the material or update the values given; assigns it to
    /// `objects` when present.
    #[default]
    Set,
    /// Assign an existing material to objects.
    Assign,
    /// All materials with their main values and users.
    List,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct MaterialArgs {
    #[serde(default)]
    pub action: MaterialAction,
    #[serde(default)]
    pub name: Option<String>,
    /// [r, g, b] or [r, g, b, a], linear 0-1.
    #[serde(default)]
    pub base_color: Option<Vec<f64>>,
    #[serde(default)]
    pub metallic: Option<f64>,
    #[serde(default)]
    pub roughness: Option<f64>,
    /// Emission colour [r, g, b].
    #[serde(default)]
    pub emission: Option<Vec<f64>>,
    #[serde(default)]
    pub emission_strength: Option<f64>,
    #[serde(default)]
    pub alpha: Option<f64>,
    /// Glass-like transmission, 0-1.
    #[serde(default)]
    pub transmission: Option<f64>,
    #[serde(default)]
    pub ior: Option<f64>,
    /// Image files or image names by channel: base_color, roughness,
    /// metallic, normal, emission, alpha.
    #[serde(default)]
    pub textures: Map<String, Value>,
    /// Objects that receive the material (names or globs).
    #[serde(default)]
    pub objects: Vec<String>,
    /// Material slot to fill. Default: replace all slots.
    #[serde(default)]
    pub slot: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum MeshEditOp {
    /// Merge vertices closer than `distance` (default 0.0001).
    Merge,
    /// Recalculate normals to point outside.
    Normals,
    /// Flip all normals.
    Flip,
    Triangulate,
    /// Join triangles into quads where they are flat enough.
    Quads,
    /// Reduce triangles to `ratio` (0-1) or to about `target_tris`; with
    /// `angle`, dissolve flat regions instead.
    Decimate,
    /// Subdivision surface, `levels` times (mode "simple" keeps the shape).
    Subdivide,
    /// Rebuild as a uniform watertight mesh with cells of `voxel_size`.
    Remesh,
    FillHoles,
    /// Remove vertices and edges that belong to no face.
    DeleteLoose,
    /// Remove zero-area faces and zero-length edges.
    Degenerate,
    /// Dissolve edges between faces flatter than `angle` degrees (default 5).
    Dissolve,
    ShadeSmooth,
    ShadeFlat,
    /// Smooth, with edges sharper than `angle` degrees (default 30) kept hard.
    ShadeAuto,
    /// Replace the mesh with its convex hull (a collision shape).
    ConvexHull,
    /// Combine with `other`: mode union, difference or intersect.
    Boolean,
    /// Mirror one half onto the other: mode "+X to -X" style direction
    /// (POSITIVE_X, NEGATIVE_X, POSITIVE_Y, ...), default POSITIVE_X.
    Symmetrize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct MeshEditArgs {
    /// Mesh objects: names or globs.
    pub objects: Vec<String>,
    pub op: MeshEditOp,
    #[serde(default)]
    pub distance: Option<f64>,
    #[serde(default)]
    pub ratio: Option<f64>,
    #[serde(default)]
    pub target_tris: Option<usize>,
    #[serde(default)]
    pub levels: Option<u32>,
    #[serde(default)]
    pub voxel_size: Option<f64>,
    /// Degrees.
    #[serde(default)]
    pub angle: Option<f64>,
    /// For boolean: the cutter object. It is deleted afterwards unless
    /// keep_other is set.
    #[serde(default)]
    pub other: Option<String>,
    #[serde(default)]
    pub keep_other: bool,
    #[serde(default)]
    pub mode: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum UvMethod {
    /// Automatic islands split by angle: good default for hard-surface models.
    #[default]
    Smart,
    /// Unwrap along the edges marked as seams (angle based).
    Unwrap,
    Cube,
    Cylinder,
    Sphere,
    /// Every face gets its own space: for lightmaps and baking.
    Lightmap,
    /// Keep the islands, only repack them into 0-1.
    Pack,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct UvArgs {
    /// Mesh objects: names or globs.
    pub objects: Vec<String>,
    #[serde(default)]
    pub method: UvMethod,
    /// For smart: faces meeting at more than this many degrees are split
    /// (default 66).
    #[serde(default)]
    pub angle_limit: Option<f64>,
    /// Space between islands as a fraction of the UV square (default 0.01).
    #[serde(default)]
    pub margin: Option<f64>,
    /// UV layer to write, created if missing. Default: the active layer.
    #[serde(default)]
    pub layer: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct BakeArgs {
    /// The object that receives the texture. It needs UVs (see the uv tool).
    pub object: String,
    /// High-poly objects to bake from onto `object`. Empty bakes the
    /// object's own surface.
    #[serde(default)]
    pub from: Vec<String>,
    /// normal, ao, diffuse, roughness, emit, combined, shadow, glossy,
    /// transmission, position, uv, environment. Default normal with `from`,
    /// else diffuse.
    #[serde(default)]
    pub kind: Option<String>,
    /// Texture size in pixels (default 1024).
    #[serde(default)]
    pub size: Option<u32>,
    /// Cycles samples (default 16; use more for ao and combined).
    #[serde(default)]
    pub samples: Option<u32>,
    /// Pixels the bake bleeds past island borders (default 16).
    #[serde(default)]
    pub margin: Option<u32>,
    /// For `from`: how far outward rays start from the low-poly surface
    /// (default 2% of the object size).
    #[serde(default)]
    pub extrusion: Option<f64>,
    /// File to save the image to (png, jpg, exr, tga). Default: kept packed
    /// in the .blend.
    #[serde(default)]
    pub output: Option<String>,
    /// Image name. Default: "<object>_<kind>".
    #[serde(default)]
    pub image: Option<String>,
    /// Wire the result into the object's material (normal map or base
    /// colour) when the kind allows it (default true).
    #[serde(default)]
    pub connect: Option<bool>,
    /// Longer side of the image returned to you (default 768, 0 = none).
    #[serde(default)]
    pub preview_size: Option<u32>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum AnimateAction {
    /// Animation channels of the target with their keyframes.
    #[default]
    Get,
    /// Insert keyframes.
    Key,
    /// Remove the keyframes of `path`, or all animation of the target.
    Clear,
    /// Set the frame range, frame rate and current frame of the scene.
    Range,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct KeyDef {
    /// Property path on the target: location, rotation_euler, scale,
    /// hide_render, data.energy, modifiers["Wave"].height, ...
    pub path: String,
    pub frame: f64,
    /// Value to set before keying: a number or an array. Omit to key the
    /// current value.
    #[serde(default)]
    pub value: Option<Value>,
    /// Array element to key (0 = X). Default: all.
    #[serde(default)]
    pub index: Option<i32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct AnimateArgs {
    #[serde(default)]
    pub action: AnimateAction,
    /// The animated datablock, addressed like inspect ("object:Cube",
    /// "material:Glow", "scene"). Not needed for range.
    #[serde(default)]
    pub target: Option<String>,
    /// For key.
    #[serde(default)]
    pub keys: Vec<KeyDef>,
    /// For key: BEZIER, LINEAR or CONSTANT for the new keyframes.
    #[serde(default)]
    pub interpolation: Option<String>,
    /// For clear: the property path whose keyframes are removed.
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub frame_start: Option<i32>,
    #[serde(default)]
    pub frame_end: Option<i32>,
    #[serde(default)]
    pub fps: Option<f64>,
    /// For range: the frame to go to.
    #[serde(default)]
    pub frame: Option<i32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct StageArgs {
    /// Objects the camera and lights are fitted to. Default: everything visible.
    #[serde(default)]
    pub targets: Vec<String>,
    /// Place a perspective camera framing the targets and make it the scene
    /// camera: iso, iso_back, front, back, left, right, top, or [x, y, z]
    /// as the direction from the subject to the camera.
    #[serde(default)]
    pub camera: Option<Value>,
    /// Focal length in mm (default 50).
    #[serde(default)]
    pub lens: Option<f64>,
    /// studio (three soft area lights), sun (sun plus sky colour), or none
    /// (remove the stage lights).
    #[serde(default)]
    pub lighting: Option<String>,
    /// World background colour [r, g, b].
    #[serde(default)]
    pub world: Option<Vec<f64>>,
    #[serde(default)]
    pub world_strength: Option<f64>,
    /// plane (a large floor under the targets), shadow_catcher (invisible
    /// floor that only shows shadows, with a transparent background), or none.
    #[serde(default)]
    pub ground: Option<String>,
    /// CYCLES, BLENDER_EEVEE or BLENDER_WORKBENCH.
    #[serde(default)]
    pub engine: Option<String>,
    #[serde(default)]
    pub samples: Option<u32>,
    /// [width, height] in pixels.
    #[serde(default)]
    pub resolution: Option<[u32; 2]>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum MeasureAction {
    /// World-space bounding box of each object and of all together.
    #[default]
    Bounds,
    /// Between the first two objects: origins, gap per axis, closest surface points.
    Distance,
    /// Cast a ray from origin along direction and report the first hit.
    Raycast,
    /// Pairs of mesh objects whose surfaces intersect.
    Overlaps,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct MeasureArgs {
    #[serde(default)]
    pub action: MeasureAction,
    /// Names or globs. Default for bounds and overlaps: all visible objects.
    #[serde(default)]
    pub objects: Vec<String>,
    /// For raycast, world space.
    #[serde(default)]
    pub origin: Option<[f64; 3]>,
    /// For raycast. Default straight down.
    #[serde(default)]
    pub direction: Option<[f64; 3]>,
}

/// Tools that can be steps of a batch.
pub const BATCH_OPS: &[&str] = &[
    "object",
    "set",
    "modifier",
    "material",
    "mesh_edit",
    "mesh_set",
    "nodes",
    "uv",
    "animate",
    "stage",
    "scene",
    "inspect",
    "measure",
    "check",
    "mesh_get",
    "file",
    "import",
    "export",
    "exec",
];

/// Most steps one batch may hold.
pub const MAX_BATCH_STEPS: usize = 200;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct BatchStep {
    /// The tool this step calls: object, set, modifier, material, mesh_edit,
    /// mesh_set, nodes, uv, animate, stage, scene, inspect, measure, check,
    /// mesh_get, file, import, export or exec.
    pub op: String,
    /// The arguments of that tool, exactly as it takes them on its own.
    #[serde(default)]
    pub args: Map<String, Value>,
    /// Optional label echoed back in this step's result.
    #[serde(default)]
    pub id: Option<String>,
}

impl BatchStep {
    /// The typed operation this step stands for, or why it cannot run.
    pub fn to_op(&self) -> Result<Op, String> {
        fn parse<T: serde::de::DeserializeOwned>(args: &Map<String, Value>) -> Result<T, String> {
            serde_json::from_value(Value::Object(args.clone()))
                .map_err(|e| format!("bad arguments: {e}"))
        }
        let a = &self.args;
        Ok(match self.op.as_str() {
            "object" => Op::Object(parse(a)?),
            "set" => Op::Set(parse(a)?),
            "modifier" => Op::Modifier(parse(a)?),
            "material" => Op::Material(parse(a)?),
            "mesh_edit" => Op::MeshEdit(parse(a)?),
            "mesh_set" => Op::MeshSet(parse(a)?),
            "nodes" => Op::Nodes(parse(a)?),
            "uv" => Op::Uv(parse(a)?),
            "animate" => Op::Animate(parse(a)?),
            "stage" => Op::Stage(parse(a)?),
            "scene" => Op::Scene(parse(a)?),
            "inspect" => Op::Inspect(parse(a)?),
            "measure" => Op::Measure(parse(a)?),
            "check" => Op::Check(parse(a)?),
            "mesh_get" => Op::MeshGet(parse(a)?),
            "file" => Op::File(parse(a)?),
            "import" => Op::Import(parse(a)?),
            "export" => Op::Export(parse(a)?),
            "exec" => Op::Exec(parse(a)?),
            "batch" => return Err("a batch cannot contain another batch".into()),
            other => {
                return Err(format!(
                    "'{other}' cannot run in a batch. Steps can be: {}",
                    BATCH_OPS.join(", ")
                ));
            }
        })
    }
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct BatchArgs {
    /// The calls to make, in order (1 to 200).
    pub steps: Vec<BatchStep>,
    /// The scene revision the batch was planned against, as scene and file
    /// info report it. If the scene has changed since, nothing runs.
    #[serde(default)]
    pub expected_revision: Option<u64>,
    /// All or nothing (default true): the steps form one undo step, and if
    /// one fails every change is rolled back. With false each step is its own
    /// undo step and a failed step does not stop the ones after it. Files
    /// written by export or file save are not undone either way.
    #[serde(default = "yes")]
    pub atomic: bool,
    /// Only check that every step names a supported tool with valid
    /// arguments and is allowed; nothing runs.
    #[serde(default)]
    pub dry_run: bool,
    /// Name of the undo step.
    #[serde(default)]
    pub label: Option<String>,
}

impl Default for BatchArgs {
    fn default() -> Self {
        Self {
            steps: Vec::new(),
            expected_revision: None,
            atomic: true,
            dry_run: false,
            label: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn step(op: &str, args: Value) -> BatchStep {
        BatchStep {
            op: op.into(),
            args: args.as_object().cloned().unwrap_or_default(),
            id: None,
        }
    }

    #[test]
    fn batch_defaults_to_atomic() {
        let a: BatchArgs = serde_json::from_value(json!({"steps": []})).unwrap();
        assert!(a.atomic && !a.dry_run && a.expected_revision.is_none());
        assert!(BatchArgs::default().atomic);
    }

    #[test]
    fn batch_steps_parse_into_typed_ops() {
        let op = step("object", json!({"action": "create", "kind": "cube"}))
            .to_op()
            .unwrap();
        assert!(matches!(op, Op::Object(ref a) if a.kind.as_deref() == Some("cube")));
        assert!(op.mutates());
        let read = step("scene", json!({})).to_op().unwrap();
        assert!(!read.mutates());

        let bad = step("object", json!({"action": "explode"})).to_op();
        assert!(bad.unwrap_err().contains("bad arguments"));
        let missing = step("set", json!({"target": "scene"})).to_op();
        assert!(missing.unwrap_err().contains("values"));
        assert!(
            step("batch", json!({}))
                .to_op()
                .unwrap_err()
                .contains("another batch")
        );
        assert!(
            step("render", json!({}))
                .to_op()
                .unwrap_err()
                .contains("Steps can be")
        );
    }

    #[test]
    fn batch_mutates_only_when_a_step_does() {
        let mut a = BatchArgs {
            steps: vec![
                step("scene", json!({})),
                step("inspect", json!({"target": "scene"})),
            ],
            ..Default::default()
        };
        assert!(!Op::Batch(a.clone()).mutates());
        a.steps.push(step(
            "object",
            json!({"action": "delete", "objects": ["X"]}),
        ));
        assert!(Op::Batch(a.clone()).mutates());
        a.dry_run = true;
        assert!(!Op::Batch(a.clone()).mutates());
        a.dry_run = false;
        a.steps = vec![step("nope", json!({}))];
        assert!(Op::Batch(a).mutates());
    }
}
