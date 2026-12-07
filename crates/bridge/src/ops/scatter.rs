//! Seeded scattering: copies of prototype objects placed at random points
//! of surface meshes, reproducible from the seed. Sampling, exclusion and
//! spacing run in Rust on world-space triangles read in bulk.

use crate::error::{OpErr, OpResult, invalid};
use crate::lookup;
use crate::ops::look::{V3, cross, dot, norm, sub};
use crate::ops::mesh::Borrowed;
use crate::ops::util::{ensure_collection, matrix, object_mode, update};
use crate::px::{Obj, Px, foreach_get_f32, foreach_get_i32, num};
use crate::runtime;
use bmcp_proto::{FailKind, Failure, ObjectArgs, Reply};
use pyo3::prelude::*;
use serde_json::json;
use std::collections::HashMap;

pub const DEFAULT_COUNT: usize = 20;
pub const MAX_COUNT: usize = 5000;
pub const DEFAULT_SEED: u64 = 42;
const DEFAULT_COLLECTION: &str = "Scatter";
/// Candidate points tried per requested copy before giving up.
const ATTEMPTS_PER_COPY: usize = 50;
/// Instances listed in the text reply; the structured data has all of them.
const LISTED: usize = 10;

/// SplitMix64: tiny, fast and identical on every platform.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in [0, 1).
    pub fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }

    pub fn range(&mut self, lo: f64, hi: f64) -> f64 {
        lo + (hi - lo) * self.unit()
    }

    pub fn below(&mut self, n: usize) -> usize {
        ((self.unit() * n as f64) as usize).min(n.saturating_sub(1))
    }
}

pub type Tri = [V3; 3];

fn tri_normal(t: &Tri) -> (V3, f64) {
    let c = cross(sub(t[1], t[0]), sub(t[2], t[0]));
    let len = dot(c, c).sqrt();
    (norm(c), len / 2.0)
}

/// Triangles weighted by area, to draw evenly spread points from.
pub struct Surface {
    tris: Vec<(Tri, V3)>,
    cdf: Vec<f64>,
}

impl Surface {
    /// Keeps only faces looking up unless every face is wanted.
    pub fn new(all: impl IntoIterator<Item = Tri>, upward_only: bool) -> Self {
        let mut tris = Vec::new();
        let mut cdf = Vec::new();
        let mut total = 0.0;
        for t in all {
            let (n, area) = tri_normal(&t);
            if area.is_nan() || area <= 1e-12 || (upward_only && n[2] <= 1e-6) {
                continue;
            }
            total += area;
            tris.push((t, n));
            cdf.push(total);
        }
        Self { tris, cdf }
    }

    pub fn area(&self) -> f64 {
        self.cdf.last().copied().unwrap_or(0.0)
    }

    /// A uniformly distributed point and the normal of its face.
    pub fn sample(&self, rng: &mut Rng) -> (V3, V3) {
        let r = rng.unit() * self.area();
        let i = self
            .cdf
            .partition_point(|c| *c <= r)
            .min(self.tris.len() - 1);
        let (t, n) = &self.tris[i];
        let (mut u, mut v) = (rng.unit(), rng.unit());
        if u + v > 1.0 {
            (u, v) = (1.0 - u, 1.0 - v);
        }
        let p = [0, 1, 2].map(|k| t[0][k] + u * (t[1][k] - t[0][k]) + v * (t[2][k] - t[0][k]));
        (p, *n)
    }
}

type Tri2 = [[f64; 2]; 3];

/// The area an object covers seen from above, bucketed on a grid.
pub struct Footprint {
    min: [f64; 2],
    cell: [f64; 2],
    dims: [usize; 2],
    cells: Vec<Vec<u32>>,
    tris: Vec<Tri2>,
}

const GRID: usize = 32;

fn inside(t: &Tri2, p: [f64; 2]) -> bool {
    let side =
        |a: [f64; 2], b: [f64; 2]| (b[0] - a[0]) * (p[1] - a[1]) - (b[1] - a[1]) * (p[0] - a[0]);
    let (d0, d1, d2) = (side(t[0], t[1]), side(t[1], t[2]), side(t[2], t[0]));
    let eps = 1e-12;
    let neg = d0 < -eps || d1 < -eps || d2 < -eps;
    let pos = d0 > eps || d1 > eps || d2 > eps;
    !(neg && pos)
}

impl Footprint {
    pub fn new(all: impl IntoIterator<Item = Tri>) -> Self {
        let tris: Vec<Tri2> = all
            .into_iter()
            .map(|t| t.map(|v| [v[0], v[1]]))
            .filter(|t| {
                let a = (t[1][0] - t[0][0]) * (t[2][1] - t[0][1])
                    - (t[1][1] - t[0][1]) * (t[2][0] - t[0][0]);
                a.abs() > 1e-12
            })
            .collect();
        let mut min = [f64::MAX; 2];
        let mut max = [f64::MIN; 2];
        for t in &tris {
            for v in t {
                for k in 0..2 {
                    min[k] = min[k].min(v[k]);
                    max[k] = max[k].max(v[k]);
                }
            }
        }
        let dims = [GRID, GRID];
        let cell = [0, 1].map(|k| ((max[k] - min[k]) / GRID as f64).max(1e-9));
        let mut cells = vec![Vec::new(); GRID * GRID];
        let at = |v: f64, k: usize| (((v - min[k]) / cell[k]) as usize).min(GRID - 1);
        for (i, t) in tris.iter().enumerate() {
            let lo = [0, 1].map(|k| at(t.iter().map(|v| v[k]).fold(f64::MAX, f64::min), k));
            let hi = [0, 1].map(|k| at(t.iter().map(|v| v[k]).fold(f64::MIN, f64::max), k));
            for y in lo[1]..=hi[1] {
                for x in lo[0]..=hi[0] {
                    cells[y * GRID + x].push(i as u32);
                }
            }
        }
        Self {
            min,
            cell,
            dims,
            cells,
            tris,
        }
    }

    pub fn contains(&self, p: [f64; 2]) -> bool {
        if self.tris.is_empty() {
            return false;
        }
        let mut idx = [0usize; 2];
        for k in 0..2 {
            let f = (p[k] - self.min[k]) / self.cell[k];
            // A small margin keeps points on the outer edge inside.
            if f < -1e-6 || f > self.dims[k] as f64 + 1e-6 {
                return false;
            }
            idx[k] = (f.max(0.0) as usize).min(self.dims[k] - 1);
        }
        self.cells[idx[1] * self.dims[0] + idx[0]]
            .iter()
            .any(|&i| inside(&self.tris[i as usize], p))
    }
}

/// Placed points bucketed by min_spacing, for neighbour checks.
pub struct Spacing {
    dist: f64,
    grid: HashMap<(i64, i64), Vec<[f64; 2]>>,
}

impl Spacing {
    pub fn new(dist: f64) -> Self {
        Self {
            dist,
            grid: HashMap::new(),
        }
    }

    fn key(&self, p: [f64; 2]) -> (i64, i64) {
        (
            (p[0] / self.dist).floor() as i64,
            (p[1] / self.dist).floor() as i64,
        )
    }

    pub fn fits(&self, p: [f64; 2]) -> bool {
        if self.dist <= 0.0 {
            return true;
        }
        let (cx, cy) = self.key(p);
        let d2 = self.dist * self.dist;
        (cx - 1..=cx + 1).all(|x| {
            (cy - 1..=cy + 1).all(|y| {
                self.grid.get(&(x, y)).is_none_or(|pts| {
                    pts.iter()
                        .all(|q| (q[0] - p[0]).powi(2) + (q[1] - p[1]).powi(2) >= d2)
                })
            })
        })
    }

    pub fn add(&mut self, p: [f64; 2]) {
        if self.dist > 0.0 {
            let k = self.key(p);
            self.grid.entry(k).or_default().push(p);
        }
    }
}

/// Rotation taking +Z onto n (Rodrigues), as rows.
pub fn align_z(n: V3) -> [V3; 3] {
    let n = norm(n);
    let c = n[2];
    if c > 1.0 - 1e-12 {
        return [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
    }
    if c < -1.0 + 1e-12 {
        // Upside down: half a turn around X.
        return [[1.0, 0.0, 0.0], [0.0, -1.0, 0.0], [0.0, 0.0, -1.0]];
    }
    // axis = z x n = (-n.y, n.x, 0), sin = |axis|
    let (x, y) = (-n[1], n[0]);
    let k = 1.0 / (1.0 + c);
    [
        [c + x * x * k, x * y * k, y],
        [x * y * k, c + y * y * k, -x],
        [-y, x, c],
    ]
}

fn mul3(a: &[V3; 3], b: &[V3; 3]) -> [V3; 3] {
    let mut out = [[0.0; 3]; 3];
    for (i, row) in out.iter_mut().enumerate() {
        for (j, v) in row.iter_mut().enumerate() {
            *v = (0..3).map(|k| a[i][k] * b[k][j]).sum();
        }
    }
    out
}

fn rot_z(rad: f64) -> [V3; 3] {
    let (s, c) = rad.sin_cos();
    [[c, -s, 0.0], [s, c, 0.0], [0.0, 0.0, 1.0]]
}

/// World-space triangles of an object's evaluated mesh.
fn world_triangles(py: Python<'_>, o: &Obj<'_>) -> Result<Vec<Tri>, OpErr> {
    let b = Borrowed::get(py, o, true)?;
    let read = || -> PyResult<Vec<Tri>> {
        let _ = b.mesh.call_method0("calc_loop_triangles");
        let verts = b.mesh.g("vertices")?;
        let lt = b.mesh.g("loop_triangles")?;
        let (nv, nt) = (verts.len()?, lt.len()?);
        let co = foreach_get_f32(&verts, "co", nv * 3)?;
        let idx = foreach_get_i32(&lt, "vertices", nt * 3)?;
        let m = matrix(o)?;
        let world = |i: i32| -> V3 {
            let i = i as usize * 3;
            let (x, y, z) = (co[i] as f64, co[i + 1] as f64, co[i + 2] as f64);
            [0, 1, 2].map(|r| m[r][0] * x + m[r][1] * y + m[r][2] * z + m[r][3])
        };
        Ok(idx
            .as_chunks::<3>()
            .0
            .iter()
            .map(|t| [world(t[0]), world(t[1]), world(t[2])])
            .collect())
    };
    let res = read();
    b.done();
    Ok(res?)
}

fn range(name: &str, r: Option<[f64; 2]>, default: [f64; 2]) -> Result<[f64; 2], OpErr> {
    let r = r.unwrap_or(default);
    if !r.iter().all(|v| v.is_finite()) || r[0] > r[1] {
        return Err(invalid(format!(
            "{name} must be two finite numbers [min, max] with min <= max"
        )));
    }
    Ok(r)
}

struct Placement {
    proto: usize,
    at: V3,
    normal: V3,
    yaw: f64,
    scale: f64,
}

pub fn run(py: Python<'_>, a: &ObjectArgs, protos: &[Obj<'_>]) -> OpResult {
    if a.surface.is_empty() {
        return Err(invalid(
            "scatter needs surface: the mesh object(s) to place the copies on",
        ));
    }
    let requested = a.count.unwrap_or(DEFAULT_COUNT);
    if requested == 0 {
        return Err(invalid("count must be at least 1"));
    }
    let count = requested.min(MAX_COUNT);
    let seed = a.seed.unwrap_or(DEFAULT_SEED);
    let scale_range = range("scale_range", a.scale_range, [1.0, 1.0])?;
    if scale_range[0] <= 0.0 {
        return Err(invalid("scale_range must be above 0"));
    }
    let yaw_range = range("yaw_range", a.yaw_range, [0.0, 360.0])?;
    let spacing = a.min_spacing.unwrap_or(0.0);
    if !spacing.is_finite() || spacing < 0.0 {
        return Err(invalid("min_spacing must be a distance of 0 or more"));
    }
    let linked = a.linked.unwrap_or(true);

    object_mode(py)?;
    update(py);
    let surfaces = lookup::objects(py, &a.surface)?;
    let excluded = if a.exclude.is_empty() {
        Vec::new()
    } else {
        lookup::objects(py, &a.exclude)?
    };
    let proto_names: Vec<String> = protos
        .iter()
        .map(|o| o.string("name"))
        .collect::<PyResult<_>>()?;
    let surface_names: Vec<String> = surfaces
        .iter()
        .map(|o| o.string("name"))
        .collect::<PyResult<_>>()?;
    if let Some(p) = proto_names.iter().find(|p| surface_names.contains(p)) {
        return Err(invalid(format!(
            "'{p}' is both a prototype and a surface; scatter copies onto another object"
        )));
    }

    let mut tris = Vec::new();
    for s in &surfaces {
        tris.extend(world_triangles(py, s)?);
    }
    let surface = Surface::new(tris, !a.align_normal);
    if surface.area() <= 0.0 {
        return Err(invalid(format!(
            "{} has no {}faces to scatter on",
            surface_names.join(", "),
            if a.align_normal { "" } else { "upward-facing " }
        )));
    }
    let mut footprints = Vec::new();
    for e in &excluded {
        footprints.push(Footprint::new(world_triangles(py, e)?));
    }

    // Draws happen in a fixed order per attempt so a seed always yields the
    // same placement, whatever gets rejected.
    let mut rng = Rng::new(seed);
    let mut room = Spacing::new(spacing);
    let mut placed: Vec<Placement> = Vec::with_capacity(count);
    let (mut rejected_exclude, mut rejected_spacing) = (0usize, 0usize);
    let max_attempts = (count * ATTEMPTS_PER_COPY).max(1000);
    let mut attempts = 0;
    while placed.len() < count && attempts < max_attempts {
        attempts += 1;
        if attempts % 4096 == 0 && runtime::cancelled() {
            return Err(OpErr::Fail(Failure::new(
                FailKind::Cancelled,
                "scatter was cancelled",
            )));
        }
        let (at, normal) = surface.sample(&mut rng);
        let proto = rng.below(protos.len());
        let yaw = rng.range(yaw_range[0], yaw_range[1]);
        let scale = rng.range(scale_range[0], scale_range[1]);
        let xy = [at[0], at[1]];
        if footprints.iter().any(|f| f.contains(xy)) {
            rejected_exclude += 1;
            continue;
        }
        if !room.fits(xy) {
            rejected_spacing += 1;
            continue;
        }
        room.add(xy);
        placed.push(Placement {
            proto,
            at,
            normal,
            yaw,
            scale,
        });
    }

    let coll_name = a.collection.as_deref().unwrap_or(DEFAULT_COLLECTION);
    let coll = ensure_collection(py, coll_name)?;
    let coll_objects = coll.g("objects")?;
    let matrix_type = py.import("mathutils")?.getattr("Matrix")?;
    let bases: Vec<[V3; 3]> = protos
        .iter()
        .map(|o| {
            let m = matrix(o)?;
            Ok([0, 1, 2].map(|r| [m[r][0], m[r][1], m[r][2]]))
        })
        .collect::<PyResult<_>>()?;
    let mut instances = Vec::with_capacity(placed.len());
    for p in &placed {
        let src = &protos[p.proto];
        let copy = src.call_method0("copy")?;
        if !linked && let Some(d) = src.opt("data")? {
            copy.setattr("data", d.call_method0("copy")?)?;
        }
        if let Some(name) = &a.name {
            copy.setattr("name", name)?;
        }
        copy.setattr("parent", py.None())?;
        coll_objects.call_method1("link", (&copy,))?;
        copy.setattr("hide_viewport", false)?;
        copy.setattr("hide_render", false)?;
        let _ = copy.call_method1("hide_set", (false,));
        let mut rot = mul3(&rot_z(p.yaw.to_radians()), &bases[p.proto]);
        if a.align_normal {
            rot = mul3(&align_z(p.normal), &rot);
        }
        let m: Vec<Vec<f64>> = (0..4)
            .map(|r| {
                if r == 3 {
                    vec![0.0, 0.0, 0.0, 1.0]
                } else {
                    let s = p.scale;
                    vec![rot[r][0] * s, rot[r][1] * s, rot[r][2] * s, p.at[r]]
                }
            })
            .collect();
        copy.setattr("matrix_world", matrix_type.call1((m,))?)?;
        instances.push(json!({
            "name": copy.string("name")?,
            "prototype": proto_names[p.proto],
            "location": p.at,
            "yaw": p.yaw,
            "scale": p.scale,
        }));
    }
    update(py);

    let mut text = format!(
        "Scattered {} of {count} cop{} of {} onto {} into collection {} (seed {seed}, {}).",
        placed.len(),
        if count == 1 { "y" } else { "ies" },
        proto_names.join(", "),
        surface_names.join(", "),
        coll.string("name")?,
        if linked {
            "sharing their data"
        } else {
            "with their own data"
        }
    );
    if requested > count {
        text.push_str(&format!(" count {requested} was capped at {MAX_COUNT}."));
    }
    if rejected_exclude + rejected_spacing > 0 {
        text.push_str(&format!(
            " Rejected {} candidate point(s): {rejected_exclude} inside exclude, {rejected_spacing} closer than min_spacing.",
            rejected_exclude + rejected_spacing
        ));
    }
    if placed.len() < count {
        text.push_str(&format!(
            " Only {} fitted after {attempts} tries: lower count or min_spacing, or give a larger surface.",
            placed.len()
        ));
    }
    for i in instances.iter().take(LISTED) {
        let at = i["location"].as_array().cloned().unwrap_or_default();
        let at: Vec<String> = at.iter().map(|v| num(v.as_f64().unwrap_or(0.0))).collect();
        text.push_str(&format!(
            "\n{}: loc ({}) yaw {} scale {}",
            i["name"].as_str().unwrap_or_default(),
            at.join(", "),
            num(i["yaw"].as_f64().unwrap_or(0.0)),
            num(i["scale"].as_f64().unwrap_or(1.0))
        ));
    }
    if instances.len() > LISTED {
        text.push_str(&format!("\n... and {} more", instances.len() - LISTED));
    }
    let data = json!({
        "placed": placed.len(),
        "requested": count,
        "seed": seed,
        "attempts": attempts,
        "rejected": {
            "exclude": rejected_exclude,
            "spacing": rejected_spacing,
            "total": rejected_exclude + rejected_spacing,
        },
        "collection": coll.string("name")?,
        "linked": linked,
        "instances": instances,
    });
    Ok(Reply {
        text,
        data: Some(data),
        blobs: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quad(min: [f64; 2], max: [f64; 2], z: f64) -> Vec<Tri> {
        let (a, b, c, d) = (
            [min[0], min[1], z],
            [max[0], min[1], z],
            [max[0], max[1], z],
            [min[0], max[1], z],
        );
        vec![[a, b, c], [a, c, d]]
    }

    #[test]
    fn rng_is_reproducible_and_in_range() {
        let (mut a, mut b) = (Rng::new(7), Rng::new(7));
        for _ in 0..1000 {
            let x = a.unit();
            assert_eq!(x, b.unit());
            assert!((0.0..1.0).contains(&x));
            assert!(a.below(3) < 3 && b.below(3) < 3);
        }
        assert_ne!(Rng::new(1).next_u64(), Rng::new(2).next_u64());
    }

    #[test]
    fn surface_samples_stay_on_upward_faces() {
        let mut tris = quad([-5.0, -5.0], [5.0, 5.0], 1.5);
        // A downward face must never be used.
        tris.push([[0.0, 0.0, -3.0], [0.0, 1.0, -3.0], [1.0, 0.0, -3.0]]);
        let s = Surface::new(tris, true);
        assert!((s.area() - 100.0).abs() < 1e-9);
        let mut rng = Rng::new(3);
        for _ in 0..500 {
            let (p, n) = s.sample(&mut rng);
            assert!((p[2] - 1.5).abs() < 1e-12);
            assert!(p[0].abs() <= 5.0 && p[1].abs() <= 5.0);
            assert!((n[2] - 1.0).abs() < 1e-12);
        }
    }

    #[test]
    fn footprint_and_spacing() {
        let f = Footprint::new(quad([-1.0, -1.0], [1.0, 1.0], 0.5));
        assert!(f.contains([0.0, 0.0]));
        assert!(f.contains([0.99, -0.99]));
        assert!(!f.contains([1.2, 0.0]));
        assert!(!f.contains([0.0, -3.0]));
        let mut s = Spacing::new(0.5);
        assert!(s.fits([0.0, 0.0]));
        s.add([0.0, 0.0]);
        assert!(!s.fits([0.3, 0.3]));
        assert!(s.fits([0.4, 0.4]));
        assert!(Spacing::new(0.0).fits([0.0, 0.0]));
    }

    #[test]
    fn align_z_maps_z_onto_the_normal() {
        for n in [
            [0.0, 0.0, 1.0],
            [1.0, 0.0, 0.0],
            [0.3, -0.4, 0.5],
            [0.0, 0.0, -1.0],
        ] {
            let r = align_z(n);
            let n = norm(n);
            let z = [r[0][2], r[1][2], r[2][2]];
            for k in 0..3 {
                assert!((z[k] - n[k]).abs() < 1e-9, "{n:?} -> {z:?}");
            }
        }
    }
}
