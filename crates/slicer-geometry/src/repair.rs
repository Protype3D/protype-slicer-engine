//! The last repairs an import can make from the corners the file gave it.
//!
//! A third face on an edge often belongs to a thin fin, or to a membrane
//! between two halves of a solid. First cancel coincident triangles. Then
//! follow ordinary pairs of faces from the crowded edge to find the smallest
//! sheet that could account for the extra winding. Removing one sheet can
//! turn several crowded edges into ordinary pairs, so start afresh each time.
//!
//! A remaining rim can bound a patch only when it is simple, small and flat.
//! The scale and area budget belong to its own shell: a large part elsewhere
//! in the file says nothing about how much of this one could be missing.
//! A failed attempt leaves the caller's triangles intact for the refusal.
//!
//! Even a closed mesh can count the same volume twice. When outward shells
//! could overlap, give the kernel each separately and take their union before
//! a boolean can cut through them. A negative shell might be a cavity and
//! must stay with the wall around it.

use std::collections::BTreeMap;
use std::fmt;

use manifold_rust::manifold::Manifold;
use manifold_rust::types::{Error as KernelError, MeshGL64, OpType};

use crate::mesh::{count_unpaired, cross, dot, norm, sub};
use crate::open_mesh::{
    ear_height, faces_of_edges, in_triangle, neighbours, root, Shells, MIN_EAR_HEIGHT_MM,
};
use crate::shared_edge::split_shared_edges;

type Vertex = [f64; 3];
type Face = [usize; 3];
type Edges = BTreeMap<(usize, usize), Vec<(usize, bool)>>;

const MAX_SHEETS: usize = 16;
/// Allow an equatorial membrane (a quarter of a sphere's surface area).
const MAX_DROPPED_AREA_FRACTION: f64 = 0.30;
const MAX_HOLES: usize = 32;
const MAX_CORNERS: usize = 128;

/// Changes made to the surface, apart from joining T-junctions.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct RepairReport {
    pub duplicate_faces: usize,
    pub dropped_sheets: usize,
    pub dropped_faces: usize,
    pub dropped_area_mm2: f64,
    pub closed_holes: usize,
    pub patch_triangles: usize,
    /// Shells in a union that removed overlap, including disjoint ones.
    pub merged_shells: usize,
}

impl RepairReport {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    pub fn add(&mut self, other: &Self) {
        self.duplicate_faces += other.duplicate_faces;
        self.dropped_sheets += other.dropped_sheets;
        self.dropped_faces += other.dropped_faces;
        self.dropped_area_mm2 += other.dropped_area_mm2;
        self.closed_holes += other.closed_holes;
        self.patch_triangles += other.patch_triangles;
        self.merged_shells += other.merged_shells;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepairStop {
    DropLimit,
    TooManyHoles,
    HoleNotSimple,
    HoleTooComplex,
    HoleTooLarge,
    HoleNotPlanar,
    HolePatchFailed,
    HolePatchTooLarge,
    HolesOverlap,
    FlippedEdges,
    StillOpen,
}

impl fmt::Display for RepairStop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::DropLimit => "drop_limit",
            Self::TooManyHoles => "too_many_holes",
            Self::HoleNotSimple => "hole_not_simple",
            Self::HoleTooComplex => "hole_too_complex",
            Self::HoleTooLarge => "hole_too_large",
            Self::HoleNotPlanar => "hole_not_planar",
            Self::HolePatchFailed => "hole_patch_failed",
            Self::HolePatchTooLarge => "hole_patch_too_large",
            Self::HolesOverlap => "holes_overlap",
            Self::FlippedEdges => "flipped_edges",
            Self::StillOpen => "still_open",
        })
    }
}

pub(crate) struct Repaired {
    pub vertices: Vec<Vertex>,
    pub triangles: Vec<Face>,
    /// Input face retained or owning the first edge of the patched rim.
    #[allow(dead_code)] // the closed worker moves a surface by it; nothing in the daemon does
    pub origin: Vec<usize>,
    pub report: RepairReport,
}

pub(crate) fn repair_open_mesh(
    vertices: &[Vertex],
    triangles: &[Face],
) -> Result<Repaired, RepairStop> {
    let (mut faces, mut origin) = cancel_duplicates(triangles);
    let mut report = RepairReport {
        duplicate_faces: triangles.len() - faces.len(),
        ..RepairReport::default()
    };
    let edges = drop_sheets(vertices, &mut faces, &mut origin, &mut report)?;
    close_holes(vertices, &mut faces, &mut origin, &edges, &mut report)?;
    drop(edges);
    let vertices = compact(vertices, &mut faces);
    let (vertices, triangles) = if count_unpaired(faces.iter().copied()) == 0 {
        (vertices, faces)
    } else {
        split_shared_edges(&vertices, &faces).ok_or(RepairStop::StillOpen)?
    };
    Ok(Repaired {
        vertices,
        triangles,
        origin,
        report,
    })
}

/// Sort by corners and then face index. Each group contributes at most one
/// face, in the position of the first face wound with its net winding.
fn cancel_duplicates(triangles: &[Face]) -> (Vec<Face>, Vec<usize>) {
    let mut ordered: Vec<_> = triangles
        .iter()
        .enumerate()
        .map(|(i, &[a, b, c])| {
            let mut key = [a, b, c];
            key.sort_unstable();
            let odd = (a > b) ^ (b > c) ^ (a > c);
            (key, i, !odd)
        })
        .collect();
    ordered.sort_unstable();
    let mut keep = vec![false; triangles.len()];
    for group in ordered.chunk_by(|a, b| a.0 == b.0) {
        let forward = group.iter().filter(|t| t.2).count();
        if 2 * forward != group.len() {
            let positive = 2 * forward > group.len();
            if let Some(&(_, i, _)) = group.iter().find(|t| t.2 == positive) {
                keep[i] = true;
            }
        }
    }
    triangles
        .iter()
        .enumerate()
        .filter_map(|(i, &face)| keep[i].then_some((face, i)))
        .unzip()
}

fn area(vertices: &[Vertex], face: Face) -> f64 {
    let [a, b, c] = face.map(|v| vertices[v]);
    norm(cross(sub(b, a), sub(c, a))) / 2.0
}

/// Return the last edge table for walking the rims. Only a pair of opposite
/// windings can join two faces into one sheet. The lowest face index names it.
fn drop_sheets(
    vertices: &[Vertex],
    faces: &mut Vec<Face>,
    origin: &mut Vec<usize>,
    report: &mut RepairReport,
) -> Result<Edges, RepairStop> {
    let limit = MAX_DROPPED_AREA_FRACTION * faces.iter().map(|&f| area(vertices, f)).sum::<f64>();
    loop {
        let edges = faces_of_edges(faces);
        let crowded = edges.values().filter(|s| s.len() >= 3).find_map(|s| {
            let twice_forward = 2 * s.iter().filter(|side| side.1).count();
            (twice_forward != s.len()).then_some((s, twice_forward > s.len()))
        });
        let Some((sides, direction)) = crowded else {
            return Ok(edges);
        };
        if report.dropped_sheets == MAX_SHEETS {
            return Err(RepairStop::DropLimit);
        }
        let mut parent: Vec<_> = (0..faces.len()).collect();
        for pair in edges.values() {
            if let &[(a, x), (b, y)] = pair.as_slice() {
                if x != y {
                    let (a, b) = (root(&mut parent, a), root(&mut parent, b));
                    parent[a.max(b)] = a.min(b);
                }
            }
        }
        let mut areas = vec![0.0; faces.len()];
        for (i, &face) in faces.iter().enumerate() {
            parent[i] = root(&mut parent, i);
            areas[parent[i]] += area(vertices, face);
        }
        let sheet = sides
            .iter()
            .filter(|side| side.1 == direction)
            .map(|side| parent[side.0])
            .min_by(|&a, &b| areas[a].total_cmp(&areas[b]).then(a.cmp(&b)))
            .expect("an unbalanced edge has a majority");
        report.dropped_area_mm2 += areas[sheet];
        if report.dropped_area_mm2 > limit {
            return Err(RepairStop::DropLimit);
        }
        let before = faces.len();
        let mut sheets = parent.iter();
        faces.retain(|_| sheets.next() != Some(&sheet));
        let mut sheets = parent.iter();
        origin.retain(|_| sheets.next() != Some(&sheet));
        report.dropped_sheets += 1;
        report.dropped_faces += before - faces.len();
    }
}

/// Reverse each exposed side so the patch and its neighbour run opposite
/// ways. Removing each successor as we walk also detects a second incoming
/// edge: a second walk cannot pass through the same corner.
fn contours(edges: &Edges) -> Result<Vec<Vec<usize>>, RepairStop> {
    let mut next = BTreeMap::new();
    for (&(low, high), sides) in edges {
        match sides.as_slice() {
            [(_, a), (_, b)] if a == b => return Err(RepairStop::FlippedEdges),
            [(_, forward)] => {
                let (from, to) = if *forward { (high, low) } else { (low, high) };
                if next.insert(from, to).is_some() {
                    return Err(RepairStop::HoleNotSimple);
                }
            }
            _ => {}
        }
    }
    let mut rings = Vec::new();
    while let Some((&first, _)) = next.first_key_value() {
        let mut ring = Vec::new();
        let mut at = first;
        loop {
            ring.push(at);
            at = next.remove(&at).ok_or(RepairStop::HoleNotSimple)?;
            if at == first {
                break;
            }
        }
        rings.push(ring);
        if rings.len() > MAX_HOLES {
            return Err(RepairStop::TooManyHoles);
        }
    }
    Ok(rings)
}

fn close_holes(
    vertices: &[Vertex],
    faces: &mut Vec<Face>,
    origin: &mut Vec<usize>,
    edges: &Edges,
    report: &mut RepairReport,
) -> Result<(), RepairStop> {
    let rings = contours(edges)?;
    if rings.is_empty() {
        return Ok(());
    }
    let shells = Shells::of(vertices.len(), faces);
    let mut budgets = BTreeMap::new();
    for ring in &rings {
        let start = ring[0];
        budgets.insert(
            shells.of_vertex[start],
            (Bounds::new(vertices[start]), 0.0, 0.0),
        );
    }
    for &face in faces.iter() {
        if let Some((bounds, surface, _)) = budgets.get_mut(&shells.of_vertex[face[0]]) {
            for i in face {
                bounds.include(vertices[i]);
            }
            *surface += area(vertices, face);
        }
    }
    // A hole around another hole, or two holes tangled in one plane, would get
    // patches lying on top of each other: closed by their edges, wrong as a
    // surface. Their boxes must stay apart.
    let mut patched: Vec<Bounds> = Vec::new();
    for ring in rings {
        let (bounds, surface, used) = budgets.get_mut(&shells.of_vertex[ring[0]]).unwrap();
        if !(3..=MAX_CORNERS).contains(&ring.len()) {
            return Err(RepairStop::HoleTooComplex);
        }
        let points: Vec<_> = ring.iter().map(|&i| vertices[i]).collect();
        let mut diameter: f64 = 0.0;
        for (i, &a) in points.iter().enumerate() {
            for &b in &points[..i] {
                diameter = diameter.max(norm(sub(a, b)));
            }
        }
        let span = sub(bounds.max, bounds.min).into_iter().fold(0.0, f64::max);
        if diameter > (0.25 * span).min(20.0) {
            return Err(RepairStop::HoleTooLarge);
        }
        let patch = triangulate(&points, &ring, edges, diameter)?;
        let mut spot = Bounds::new(points[0]);
        for &point in &points {
            spot.include(point);
        }
        if patched.iter().any(|other| other.meets(&spot)) {
            return Err(RepairStop::HolesOverlap);
        }
        patched.push(spot);
        *used += patch.iter().map(|&face| area(vertices, face)).sum::<f64>();
        if *used > 0.01 * *surface {
            return Err(RepairStop::HolePatchTooLarge);
        }
        report.closed_holes += 1;
        report.patch_triangles += patch.len();
        // contours starts each ring at its lowest vertex, so this key is sorted.
        let neighbour = edges[&(ring[0], ring[1])][0].0;
        origin.extend(std::iter::repeat_n(origin[neighbour], patch.len()));
        faces.extend(patch);
    }
    Ok(())
}

/// Newell's normal is the sum of successive cross products. Centre first to
/// keep a small hole far from the origin well conditioned. The projected
/// points serve only to choose ears: the patch uses the original indices.
fn triangulate(
    points: &[Vertex],
    indices: &[usize],
    edges: &Edges,
    diameter: f64,
) -> Result<Vec<Face>, RepairStop> {
    let n = points.len();
    let centre = std::array::from_fn(|k| points.iter().map(|p| p[k]).sum::<f64>() / n as f64);
    let mut projected: Vec<_> = points.iter().map(|&p| sub(p, centre)).collect();
    let mut normal = [0.0; 3];
    for i in 0..n {
        let v = cross(projected[i], projected[(i + 1) % n]);
        for k in 0..3 {
            normal[k] += v[k];
        }
    }
    let length = norm(normal);
    if length <= f64::EPSILON {
        return Err(RepairStop::HolePatchFailed);
    }
    let normal = normal.map(|x| x / length);
    for p in &mut projected {
        let distance = dot(*p, normal);
        if distance.abs() > (0.01 * diameter).min(0.1) {
            return Err(RepairStop::HoleNotPlanar);
        }
        *p = sub(*p, normal.map(|x| distance * x));
    }

    let mut ring: Vec<_> = (0..n).collect();
    let mut patch = Vec::with_capacity(n - 2);
    while ring.len() > 3 {
        let ear = (0..ring.len())
            .filter(|&i| {
                let tri = neighbours(&ring, i);
                let [a, _, b] = tri.map(|v| indices[v]);
                !edges.contains_key(&(a.min(b), a.max(b)))
                    && ear_height(&projected, &ring, i, normal) >= MIN_EAR_HEIGHT_MM
                    && !ring
                        .iter()
                        .any(|&v| !tri.contains(&v) && in_triangle(&projected, tri, v, normal))
            })
            .min_by_key(|&i| indices[ring[i]])
            .ok_or(RepairStop::HolePatchFailed)?;
        patch.push(neighbours(&ring, ear).map(|v| indices[v]));
        ring.remove(ear);
    }
    if ear_height(&projected, &ring, 1, normal) < MIN_EAR_HEIGHT_MM {
        return Err(RepairStop::HolePatchFailed);
    }
    patch.push(neighbours(&ring, 1).map(|v| indices[v]));
    Ok(patch)
}

fn compact(vertices: &[Vertex], faces: &mut [Face]) -> Vec<Vertex> {
    let mut remap = vec![usize::MAX; vertices.len()];
    for &i in faces.iter().flatten() {
        remap[i] = 0;
    }
    let mut kept = Vec::new();
    for (i, index) in remap.iter_mut().enumerate() {
        if *index != usize::MAX {
            *index = kept.len();
            kept.push(vertices[i]);
        }
    }
    for i in faces.iter_mut().flatten() {
        *i = remap[*i];
    }
    kept
}

#[derive(Clone, Copy)]
struct Bounds {
    min: Vertex,
    max: Vertex,
}

impl Bounds {
    fn new(point: Vertex) -> Self {
        Self {
            min: point,
            max: point,
        }
    }

    fn include(&mut self, point: Vertex) {
        for (i, x) in point.into_iter().enumerate() {
            self.min[i] = self.min[i].min(x);
            self.max[i] = self.max[i].max(x);
        }
    }

    fn meets(&self, other: &Self) -> bool {
        (0..3).all(|i| self.max[i] >= other.min[i] && other.max[i] >= self.min[i])
    }
}

/// Sweep along the axis with the fewest overlapping intervals. A stack of
/// individually printed parts can be thousands of shells in a single file.
fn any_overlap(boxes: &mut [Bounds]) -> bool {
    let mut best = (usize::MAX, 0);
    for axis in 0..3 {
        boxes.sort_unstable_by(|a, b| a.min[axis].total_cmp(&b.min[axis]));
        let mut ends: Vec<_> = boxes.iter().map(|b| b.max[axis]).collect();
        ends.sort_unstable_by(f64::total_cmp);
        let mut end = 0;
        let mut pairs = 0usize;
        for (i, b) in boxes.iter().enumerate() {
            while ends[end] < b.min[axis] {
                end += 1;
            }
            pairs = pairs.saturating_add(i - end);
        }
        if pairs == 0 {
            return false;
        }
        best = best.min((pairs, axis));
    }
    let (_, axis) = best;
    boxes.sort_unstable_by(|a, b| a.min[axis].total_cmp(&b.min[axis]));
    boxes.iter().enumerate().any(|(i, b)| {
        boxes[i + 1..]
            .iter()
            .take_while(|next| next.min[axis] <= b.max[axis])
            .any(|next| b.meets(next))
    })
}

fn as_solid(vertices: &[Vertex], triangles: &[Face]) -> Manifold {
    Manifold::from_mesh_gl64(&MeshGL64 {
        num_prop: 3,
        vert_properties: vertices.iter().flatten().copied().collect(),
        tri_verts: triangles.iter().flatten().map(|v| *v as u64).collect(),
        ..Default::default()
    })
}

/// Keep the original vertex and face order on the single-mesh path, including
/// when the kernel declines a shell or its union.
pub(crate) fn solid_of_surface(vertices: &[Vertex], triangles: &[Face]) -> (Manifold, usize) {
    let whole = || (as_solid(vertices, triangles), 0);
    let shells = Shells::of(vertices.len(), triangles);
    if shells.count < 2 {
        return whole();
    }

    let mut parts = BTreeMap::new();
    for &face in triangles {
        let key = shells.of_vertex[face[0]];
        let origin = vertices[key];
        let (bounds, volume) = parts.entry(key).or_insert((Bounds::new(origin), 0.0));
        let [a, b, c] = face.map(|i| {
            bounds.include(vertices[i]);
            sub(vertices[i], origin)
        });
        *volume += dot(a, cross(b, c));
    }
    if parts.values().any(|&(_, volume)| volume <= 0.0) {
        return whole();
    }
    let mut boxes: Vec<_> = parts.values().map(|&(bounds, _)| bounds).collect();
    if !any_overlap(&mut boxes) {
        return whole();
    }

    // Assign each vertex a local index once, even when many pieces are
    // disjoint from the pair that made the union necessary.
    let mut meshes: BTreeMap<_, (Vec<Vertex>, Vec<Face>)> =
        parts.keys().map(|&key| (key, Default::default())).collect();
    let mut local = vec![0; vertices.len()];
    for (i, &v) in vertices.iter().enumerate() {
        if let Some((points, _)) = meshes.get_mut(&shells.of_vertex[i]) {
            local[i] = points.len();
            points.push(v);
        }
    }
    for &face in triangles {
        let (_, faces) = meshes.get_mut(&shells.of_vertex[face[0]]).unwrap();
        faces.push(face.map(|i| local[i]));
    }
    let mut solids = Vec::with_capacity(shells.count);
    for (points, faces) in meshes.into_values() {
        let solid = as_solid(&points, &faces);
        if solid.status() != KernelError::NoError {
            return whole();
        }
        solids.push(solid);
    }
    let union = Manifold::batch_boolean(&solids, OpType::Add);
    if union.status() != KernelError::NoError || union.is_empty() {
        return whole();
    }
    // The scalar triple products above count six times the signed volume.
    let sum = parts.values().map(|&(_, volume)| volume).sum::<f64>() / 6.0;
    if (sum - union.volume()).abs() <= 1e-9 * sum {
        whole()
    } else {
        (union, shells.count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn removing_a_membrane_keeps_the_input_indices_on_both_sides() {
        let vertices = [
            [0., 0., 0.],
            [1., 0., 0.],
            [1., 1., 0.],
            [0., 1., 0.],
            [0.5, 0.5, 2.],
            [0.5, 0.5, -2.],
        ];
        let faces = [
            [0, 1, 4],
            [1, 2, 4],
            [2, 3, 4],
            [3, 0, 4],
            [0, 1, 2],
            [0, 2, 3], // equatorial membrane
            [1, 0, 5],
            [2, 1, 5],
            [3, 2, 5],
            [0, 3, 5],
        ];
        let fixed = repair_open_mesh(&vertices, &faces).unwrap();
        assert_eq!(fixed.report.dropped_faces, 2);
        assert_eq!(fixed.origin, [0, 1, 2, 3, 6, 7, 8, 9]);
        assert_eq!(
            fixed.triangles,
            fixed.origin.iter().map(|&i| faces[i]).collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_patch_inherits_the_input_face_on_the_first_rim_edge() {
        // A tall pyramid missing its square base. The patch starts at 0 -> 1.
        // Face 3 runs 1 -> 0 and moves to slot 2 after removing the duplicate.
        let vertices = [
            [0., 0., 0.],
            [1., 0., 0.],
            [1., 1., 0.],
            [0., 1., 0.],
            [0.5, 0.5, -60.],
        ];
        let faces = [[2, 1, 4], [2, 1, 4], [3, 2, 4], [1, 0, 4], [0, 3, 4]];
        let fixed = repair_open_mesh(&vertices, &faces).unwrap();
        assert_eq!(fixed.report.duplicate_faces, 1);
        assert_eq!(fixed.report.patch_triangles, 2);
        assert_eq!(fixed.origin, [0, 2, 3, 4, 3, 3]);
    }

    #[test]
    fn a_seven_sided_sheet_on_two_hundred_thousand_faces_takes_under_twenty_seconds() {
        // Seven meridians and many latitude bands. A sheet partway down
        // the northern hemisphere stays under the area limit.
        const BANDS: usize = 14_287;
        let mut vertices = vec![[0., 0., 100.], [0., 0., -100.]];
        let mut faces = Vec::new();
        let at = |ring: usize, i: usize| 2 + (ring - 1) * 7 + i % 7;
        for ring in 1..BANDS {
            let phi = std::f64::consts::PI * ring as f64 / BANDS as f64;
            for i in 0..7 {
                let theta = std::f64::consts::TAU * i as f64 / 7.;
                vertices.push([
                    100. * phi.sin() * theta.cos(),
                    100. * phi.sin() * theta.sin(),
                    100. * phi.cos(),
                ]);
                let a = at(ring, i);
                let b = at(ring, i + 1);
                if ring == 1 {
                    faces.push([0, a, b]);
                } else {
                    let c = at(ring - 1, i);
                    let d = at(ring - 1, i + 1);
                    faces.extend([[c, a, b], [c, b, d]]);
                }
                if ring == BANDS - 1 {
                    faces.push([1, b, a]);
                }
            }
        }
        let ring = BANDS / 6;
        faces.extend((1..6).map(|i| [at(ring, 0), at(ring, i), at(ring, i + 1)]));
        let start = Instant::now();
        let fixed = repair_open_mesh(&vertices, &faces).unwrap();
        let elapsed = start.elapsed();
        println!("Repaired {} triangles in {elapsed:?}", faces.len());
        assert!(elapsed < Duration::from_secs(20), "repair took {elapsed:?}");
        assert_eq!(fixed.triangles.len(), 200_004);
        assert_eq!(fixed.report.dropped_faces, 5);
        assert_eq!(fixed.vertices, vertices);
    }
}
