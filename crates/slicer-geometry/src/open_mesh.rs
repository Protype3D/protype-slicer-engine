//! A mesh that is not closed: the T-junctions that only look like holes, and
//! what is wrong with the rest of it.
//!
//! A T-junction is a corner of one face standing inside an edge of the next:
//! voxel editors that merge faces write them by the thousand. The surface is
//! closed, but not by its edges, so [`count_unpaired`] calls it torn. Each such
//! edge is split here at the corners on it, and the face it bounds is cut
//! again into triangles between the corners it already had. No vertex moves and
//! none is added, so the shape stays to the bit what the file said; only which
//! corners an edge joins changes. That is the same kind of change as splitting
//! a shared edge ([`crate::shared_edge`]), and like it, it never makes up a
//! face: an edge with nothing standing on it stays open.
//!
//! Whatever is still open after that is counted by kind in [`OpenMesh`], so a
//! refusal can say what it is about instead of one number.
//!
//! Everything is walked in index order, not hash order, so the same file gives
//! the same triangles.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::mesh::{count_unpaired, cross, dot, norm, sub, WELD_TOLERANCE_MM};

/// How far a corner may stand off an open edge and still be on it: ten times
/// the weld tolerance, as far as [`SHARED_EDGE_GAP_MM`] moves things, and four
/// hundred times finer than a 0.4 mm nozzle draws.
///
/// [`SHARED_EDGE_GAP_MM`]: crate::shared_edge::SHARED_EDGE_GAP_MM
pub const T_JUNCTION_TOLERANCE_MM: f64 = 10.0 * WELD_TOLERANCE_MM;

/// How many times the joining runs over its own output at most.
const MAX_PASSES: usize = 8;

/// A face with more corners than this after its edges are split is left as it
/// was: cutting it costs the cube of its corners.
const MAX_FACE_CORNERS: usize = 512;

/// A corner less than this off the line through its neighbours does not make
/// a triangle with them.
pub(crate) const MIN_EAR_HEIGHT_MM: f64 = 1e-2 * WELD_TOLERANCE_MM;

type Vertex = [f64; 3];
type Edge = (usize, usize);

/// What is wrong with a mesh that is not closed, by kind. Every count is of
/// the mesh as it was refused: after its T-junctions were joined, when any
/// were.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct OpenMesh {
    /// Directed edges without exactly one partner running the other way: the
    /// number the refusal used to give alone.
    pub open_edges: usize,
    /// Open edges with a corner of their own shell inside them that could not
    /// be joined.
    pub t_junction_edges: usize,
    /// Edges of one face: the rims of holes.
    pub boundary_edges: usize,
    /// Rims that close on themselves.
    pub boundary_loops: usize,
    /// Rims that do not.
    pub open_chains: usize,
    /// Edges of three faces or more.
    pub non_manifold_edges: usize,
    /// Edges with an odd number of faces, at least three.
    pub odd_edges: usize,
    /// Edges with an even number of faces, at least four.
    pub even_edges: usize,
    /// Edges of two faces wound the same way along them.
    pub flipped_edges: usize,
    /// Pieces of the mesh that share no corner.
    pub shells: usize,
    /// Open edges whose T-junctions were joined before the mesh was counted.
    pub joined_t_junction_edges: usize,
    /// Why the bounded repair left the mesh as surveyed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repair_stopped: Option<String>,
}

impl std::fmt::Display for OpenMesh {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut kinds = Vec::new();
        if self.t_junction_edges > 0 {
            kinds.push(format!(
                "{} with a corner of the mesh inside them (T-junctions)",
                edges(self.t_junction_edges)
            ));
        }
        if self.boundary_edges > 0 {
            kinds.push(format!(
                "{} border holes ({}, {})",
                edges(self.boundary_edges),
                counted(self.boundary_loops, "closed loop", "closed loops"),
                counted(self.open_chains, "open chain", "open chains"),
            ));
        }
        if self.non_manifold_edges > 0 {
            kinds.push(format!(
                "{} three or more faces",
                counted(self.non_manifold_edges, "edge has", "edges have")
            ));
        }
        if self.flipped_edges > 0 {
            kinds.push(format!(
                "{} on direction",
                counted(
                    self.flipped_edges,
                    "pair of faces disagrees",
                    "pairs of faces disagree"
                )
            ));
        }
        write!(
            f,
            "{} no single partner",
            counted(self.open_edges, "edge has", "edges have")
        )?;
        if !kinds.is_empty() {
            write!(f, " — {}", kinds.join(", "))?;
        }
        write!(
            f,
            "; {}",
            counted(self.shells, "separate shell", "separate shells")
        )?;
        if let Some(reason) = &self.repair_stopped {
            write!(f, "; repair stopped: {reason}")?;
        }
        Ok(())
    }
}

fn counted(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn edges(n: usize) -> String {
    counted(n, "edge", "edges")
}

/// The triangles of a mesh with its T-junctions joined.
pub(crate) struct Joined {
    pub triangles: Vec<[usize; 3]>,
    /// For each triangle, the triangle of the input it was cut from: a `pose`
    /// reads it. This file is the same in the daemon, where nothing does.
    #[allow(dead_code)]
    pub origin: Vec<usize>,
    /// Open edges that were split at the corners inside them.
    pub edges: usize,
}

/// `triangles` with every open edge split at the corners of its own shell that
/// stand inside it, or `None` when no open edge has one.
///
/// A split can leave a new open edge with a corner inside it, so the joining
/// runs again on what it gave, until a pass joins nothing or [`MAX_PASSES`]
/// have run.
pub(crate) fn join_t_junctions(vertices: &[Vertex], triangles: &[[usize; 3]]) -> Option<Joined> {
    let mut joined: Option<Joined> = None;
    for _ in 0..MAX_PASSES {
        let current = joined.as_ref().map_or(triangles, |j| &j.triangles);
        let Some(pass) = join_once(vertices, current) else {
            break;
        };
        joined = Some(match joined {
            None => pass,
            Some(before) => Joined {
                origin: pass
                    .origin
                    .iter()
                    .map(|&face| before.origin[face])
                    .collect(),
                triangles: pass.triangles,
                edges: before.edges + pass.edges,
            },
        });
    }
    joined
}

fn join_once(vertices: &[Vertex], triangles: &[[usize; 3]]) -> Option<Joined> {
    let shells = Shells::of(vertices.len(), triangles);
    let faces = faces_of_edges(triangles);
    let inside = corners_inside_open_edges(vertices, &faces, &shells);
    if inside.is_empty() {
        return None;
    }

    let mut out = Vec::with_capacity(triangles.len() + inside.len() * 2);
    let mut origin = Vec::with_capacity(out.capacity());
    let mut joined = 0;
    // Cuts made in this pass: two faces lying on one another must not both
    // cut along one line.
    let mut made = BTreeSet::new();
    for (face, &[a, b, c]) in triangles.iter().enumerate() {
        let mut ring = Vec::with_capacity(3);
        let mut split = 0;
        for (from, to) in [(a, b), (b, c), (c, a)] {
            ring.push(from);
            let key = (from.min(to), from.max(to));
            if let Some(on) = inside.get(&key) {
                split += 1;
                if from < to {
                    ring.extend(on.iter().copied());
                } else {
                    ring.extend(on.iter().rev().copied());
                }
            }
        }
        let cut = (split > 0)
            .then(|| cut_into_triangles(vertices, &faces, &mut made, [a, b, c], &ring))
            .flatten();
        match cut {
            Some(cut) => {
                joined += split;
                origin.extend(std::iter::repeat_n(face, cut.len()));
                out.extend(cut);
            }
            None => {
                origin.push(face);
                out.push([a, b, c]);
            }
        }
    }
    (joined > 0).then_some(Joined {
        triangles: out,
        origin,
        edges: joined,
    })
}

/// Count what is wrong with `triangles`, after `joined` open edges had their
/// T-junctions joined.
pub(crate) fn survey(vertices: &[Vertex], triangles: &[[usize; 3]], joined: usize) -> OpenMesh {
    let shells = Shells::of(vertices.len(), triangles);
    let faces = faces_of_edges(triangles);
    let mut survey = OpenMesh {
        open_edges: count_unpaired(triangles.iter().copied()),
        t_junction_edges: corners_inside_open_edges(vertices, &faces, &shells).len(),
        shells: shells.count,
        joined_t_junction_edges: joined,
        ..OpenMesh::default()
    };
    for sides in faces.values() {
        match sides.len() {
            1 => survey.boundary_edges += 1,
            2 if sides[0].1 == sides[1].1 => survey.flipped_edges += 1,
            2 => {}
            n if n.is_multiple_of(2) => survey.even_edges += 1,
            _ => survey.odd_edges += 1,
        }
    }
    survey.non_manifold_edges = survey.odd_edges + survey.even_edges;
    (survey.boundary_loops, survey.open_chains) = rims(&faces);
    survey
}

/// The faces on each edge, and whether each runs along it from its lower
/// vertex index to its higher one.
pub(crate) fn faces_of_edges(triangles: &[[usize; 3]]) -> BTreeMap<Edge, Vec<(usize, bool)>> {
    let mut edges: BTreeMap<Edge, Vec<(usize, bool)>> = BTreeMap::new();
    for (face, &[a, b, c]) in triangles.iter().enumerate() {
        for (from, to) in [(a, b), (b, c), (c, a)] {
            edges
                .entry((from.min(to), from.max(to)))
                .or_default()
                .push((face, from < to));
        }
    }
    edges
}

/// Which shell each vertex belongs to: vertices joined through faces.
pub(crate) struct Shells {
    pub(crate) of_vertex: Vec<usize>,
    pub(crate) count: usize,
}

impl Shells {
    pub(crate) fn of(vertex_count: usize, triangles: &[[usize; 3]]) -> Self {
        let mut parent: Vec<usize> = (0..vertex_count).collect();
        let mut used = vec![false; vertex_count];
        for &[a, b, c] in triangles {
            for v in [a, b, c] {
                used[v] = true;
            }
            for v in [b, c] {
                let (x, y) = (root(&mut parent, a), root(&mut parent, v));
                if x != y {
                    parent[x.max(y)] = x.min(y);
                }
            }
        }
        let of_vertex: Vec<usize> = (0..vertex_count).map(|v| root(&mut parent, v)).collect();
        let count = (0..vertex_count)
            .filter(|&v| used[v] && of_vertex[v] == v)
            .count();
        Self { of_vertex, count }
    }
}

pub(crate) fn root(parent: &mut [usize], mut at: usize) -> usize {
    while parent[at] != at {
        parent[at] = parent[parent[at]];
        at = parent[at];
    }
    at
}

/// For each open edge with corners of its own shell inside it, those corners
/// in order from its lower vertex index to its higher one.
///
/// Only corners of open edges are looked for: a corner every edge of which is
/// paired is not where a face is missing. The corners are put on a grid as
/// coarse as an average open edge, and each edge looks in the cells round
/// points along it no further apart than a cell.
fn corners_inside_open_edges(
    vertices: &[Vertex],
    faces: &BTreeMap<Edge, Vec<(usize, bool)>>,
    shells: &Shells,
) -> BTreeMap<Edge, Vec<usize>> {
    let open: Vec<Edge> = faces
        .iter()
        .filter(|(_, sides)| sides.len() == 1)
        .map(|(edge, _)| *edge)
        .collect();
    if open.is_empty() {
        return BTreeMap::new();
    }
    let corners: BTreeSet<usize> = open.iter().flat_map(|&(a, b)| [a, b]).collect();
    let mean = open
        .iter()
        .map(|&(a, b)| norm(sub(vertices[b], vertices[a])))
        .sum::<f64>()
        / open.len() as f64;
    let cell = mean.max(4.0 * T_JUNCTION_TOLERANCE_MM);
    let cell_of = |p: Vertex| p.map(|x| (x / cell).floor() as i64);
    let mut grid: HashMap<[i64; 3], Vec<usize>> = HashMap::new();
    for &v in &corners {
        grid.entry(cell_of(vertices[v])).or_default().push(v);
    }

    let mut inside = BTreeMap::new();
    for &(low, high) in &open {
        let start = vertices[low];
        let along = sub(vertices[high], start);
        let length = norm(along);
        if length <= 2.0 * WELD_TOLERANCE_MM {
            continue;
        }
        let steps = (length / cell).ceil() as usize;
        let mut near = BTreeSet::new();
        for step in 0..=steps {
            let t = step as f64 / steps as f64;
            let [x, y, z] = cell_of([
                start[0] + along[0] * t,
                start[1] + along[1] * t,
                start[2] + along[2] * t,
            ]);
            for dx in -1..=1 {
                for dy in -1..=1 {
                    for dz in -1..=1 {
                        if let Some(found) = grid.get(&[x + dx, y + dy, z + dz]) {
                            near.extend(found.iter().copied());
                        }
                    }
                }
            }
        }
        let shell = shells.of_vertex[low];
        let mut on: Vec<(f64, usize)> = near
            .into_iter()
            .filter(|&v| v != low && v != high && shells.of_vertex[v] == shell)
            .filter_map(|v| {
                let offset = sub(vertices[v], start);
                let at = dot(offset, along) / length;
                if at <= WELD_TOLERANCE_MM || at >= length - WELD_TOLERANCE_MM {
                    return None;
                }
                let off_line = norm(cross(offset, along)) / length;
                (off_line <= T_JUNCTION_TOLERANCE_MM).then_some((at, v))
            })
            .collect();
        if on.is_empty() {
            continue;
        }
        on.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        inside.insert((low, high), on.into_iter().map(|(_, v)| v).collect());
    }
    inside
}

/// A face given as its corners in winding order, some of them inside its
/// edges, cut into triangles between those corners and no others: each time
/// the corner whose triangle with its neighbours is the least thin, and whose
/// cut does not run along an edge the mesh already has: that edge would get a
/// third face. `None` when
/// the face will not cut cleanly; the caller keeps it whole.
///
/// A face thinner than [`T_JUNCTION_TOLERANCE_MM`] has no shape to keep, and
/// no clean cut either: it is cut as a fan from its first corner, into pieces
/// as thin as it was. Rigged and scanned meshes hold such slivers.
fn cut_into_triangles(
    vertices: &[Vertex],
    edges: &BTreeMap<Edge, Vec<(usize, bool)>>,
    made: &mut BTreeSet<Edge>,
    face: [usize; 3],
    ring: &[usize],
) -> Option<Vec<[usize; 3]>> {
    if ring.len() > MAX_FACE_CORNERS || ring.iter().collect::<BTreeSet<_>>().len() != ring.len() {
        return None;
    }
    if thickness(vertices, face) <= T_JUNCTION_TOLERANCE_MM {
        let n = ring.len();
        let fan = |apex: usize| -> Vec<[usize; 3]> {
            (1..n - 1)
                .map(|i| [ring[apex], ring[(apex + i) % n], ring[(apex + i + 1) % n]])
                .collect()
        };
        // From the first corner whose fan adds no edge the mesh has.
        let apex = (0..n)
            .find(|&apex| {
                (2..n - 1).all(|i| {
                    let (p, q) = (ring[apex], ring[(apex + i) % n]);
                    fresh(edges, made, p, q)
                })
            })
            .unwrap_or(0);
        for i in 2..n - 1 {
            let (p, q) = (ring[apex], ring[(apex + i) % n]);
            made.insert((p.min(q), p.max(q)));
        }
        return Some(fan(apex));
    }
    let normal = {
        let [a, b, c] = face.map(|v| vertices[v]);
        let area = cross(sub(b, a), sub(c, a));
        let length = norm(area);
        area.map(|x| x / length)
    };
    let mut ring = ring.to_vec();
    let mut out = Vec::with_capacity(ring.len() - 2);
    while ring.len() > 3 {
        let n = ring.len();
        let mut best: Option<((bool, f64), usize)> = None;
        for i in 0..n {
            if ear_height(vertices, &ring, i, normal) <= MIN_EAR_HEIGHT_MM {
                continue;
            }
            let [p, c, q] = neighbours(&ring, i);
            // Every other corner, not only those where the ring bends back:
            // a corner inside an edge lies on the line of its neighbours, and
            // cutting across it would leave a triangle with no area.
            let blocked = ring
                .iter()
                .filter(|v| ![p, c, q].contains(v))
                .any(|&v| in_triangle(vertices, [p, c, q], v, normal));
            if blocked {
                continue;
            }
            let quality = (
                fresh(edges, made, p, q),
                ear_quality(vertices, [p, c, q], normal),
            );
            // A cut along a fresh line beats any cut along an edge in use.
            if best
                .is_none_or(|(b, _)| (quality.0 && !b.0) || (quality.0 == b.0 && quality.1 > b.1))
            {
                best = Some((quality, i));
            }
        }
        let (_, i) = best?;
        out.push(neighbours(&ring, i));
        ring.remove(i);
    }
    if ear_height(vertices, &ring, 1, normal) <= MIN_EAR_HEIGHT_MM {
        return None;
    }
    out.push([ring[0], ring[1], ring[2]]);
    // The cuts are the sides of the triangles that are not sides of the ring.
    for &[p, _, q] in &out[..out.len() - 1] {
        made.insert((p.min(q), p.max(q)));
    }
    Some(out)
}

/// Whether a cut from `p` to `q` would be an edge nothing else has.
fn fresh(
    edges: &BTreeMap<Edge, Vec<(usize, bool)>>,
    made: &BTreeSet<Edge>,
    p: usize,
    q: usize,
) -> bool {
    let key = (p.min(q), p.max(q));
    !edges.contains_key(&key) && !made.contains(&key)
}

/// Twice the area of a triangle over its longest side: how far its far corner
/// stands off that side.
fn thickness(vertices: &[Vertex], face: [usize; 3]) -> f64 {
    let [a, b, c] = face.map(|v| vertices[v]);
    let longest = [sub(b, a), sub(c, b), sub(a, c)]
        .map(norm)
        .into_iter()
        .fold(0.0, f64::max);
    if longest <= f64::EPSILON {
        return 0.0;
    }
    norm(cross(sub(b, a), sub(c, a))) / longest
}

pub(crate) fn neighbours(ring: &[usize], i: usize) -> [usize; 3] {
    let n = ring.len();
    [ring[(i + n - 1) % n], ring[i], ring[(i + 1) % n]]
}

/// How far corner `i` stands off the line through its neighbours, towards the
/// outside of the turn the face winds by: negative where the ring bends back.
pub(crate) fn ear_height(vertices: &[Vertex], ring: &[usize], i: usize, normal: Vertex) -> f64 {
    let [p, c, q] = neighbours(ring, i).map(|v| vertices[v]);
    let base = norm(sub(q, p));
    if base <= f64::EPSILON {
        return 0.0;
    }
    dot(cross(sub(c, p), sub(q, c)), normal) / base
}

/// Twice the area over the sum of the squared sides: largest for an
/// equilateral triangle, near zero for a sliver.
fn ear_quality(vertices: &[Vertex], [p, c, q]: [usize; 3], normal: Vertex) -> f64 {
    let [p, c, q] = [p, c, q].map(|v| vertices[v]);
    let area = dot(cross(sub(c, p), sub(q, p)), normal);
    let sides = dot(sub(c, p), sub(c, p)) + dot(sub(q, c), sub(q, c)) + dot(sub(p, q), sub(p, q));
    area / sides
}

/// Whether `v` lies inside triangle `tri` or on its sides, seen along `normal`:
/// on them within [`MIN_EAR_HEIGHT_MM`].
pub(crate) fn in_triangle(vertices: &[Vertex], tri: [usize; 3], v: usize, normal: Vertex) -> bool {
    let x = vertices[v];
    (0..3).all(|k| {
        let from = vertices[tri[k]];
        let side = sub(vertices[tri[(k + 1) % 3]], from);
        let length = norm(side);
        length > f64::EPSILON
            && dot(cross(side, sub(x, from)), normal) / length >= -MIN_EAR_HEIGHT_MM
    })
}

/// How the rims of the holes run: closed loops and open chains. A rim is
/// walked along its edges as their faces wind them, so a corner where two rims
/// touch does not merge them.
fn rims(faces: &BTreeMap<Edge, Vec<(usize, bool)>>) -> (usize, usize) {
    let mut out: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (&(low, high), sides) in faces {
        if let [(_, forward)] = sides.as_slice() {
            let (from, to) = if *forward { (low, high) } else { (high, low) };
            out.entry(from).or_default().push(to);
        }
    }
    let mut used: BTreeSet<(usize, usize)> = BTreeSet::new();
    let (mut loops, mut chains) = (0, 0);
    let starts: Vec<(usize, usize)> = out
        .iter()
        .flat_map(|(&from, tos)| tos.iter().map(move |&to| (from, to)))
        .collect();
    for (first, second) in starts {
        if !used.insert((first, second)) {
            continue;
        }
        let mut at = second;
        loop {
            if at == first {
                loops += 1;
                break;
            }
            let next = out
                .get(&at)
                .and_then(|tos| tos.iter().find(|&&to| !used.contains(&(at, to))).copied());
            match next {
                Some(to) => {
                    used.insert((at, to));
                    at = to;
                }
                None => {
                    chains += 1;
                    break;
                }
            }
        }
    }
    (loops, chains)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A square of side 2 as two triangles, and a third triangle whose corner
    /// stands in the middle of the square's lower edge.
    fn square_and_a_corner_on_its_edge() -> (Vec<Vertex>, Vec<[usize; 3]>) {
        let vertices = vec![
            [0.0, 0.0, 0.0],
            [2.0, 0.0, 0.0],
            [2.0, 2.0, 0.0],
            [0.0, 2.0, 0.0],
            [1.0, 0.0, 0.0],
            [1.0, -1.0, 0.0],
        ];
        // The square winds counter-clockwise; the triangles below it wind the
        // other way along the shared line, as a closed surface would.
        let triangles = vec![[0, 1, 2], [0, 2, 3], [4, 0, 5], [1, 4, 5]];
        (vertices, triangles)
    }

    #[test]
    fn a_corner_inside_an_open_edge_splits_it_without_new_vertices() {
        let (vertices, triangles) = square_and_a_corner_on_its_edge();

        let joined = join_t_junctions(&vertices, &triangles).expect("a T-junction");

        assert_eq!(joined.edges, 1);
        assert_eq!(joined.triangles.len(), 5);
        assert_eq!(joined.origin, vec![0, 0, 1, 2, 3]);
        assert!(joined
            .triangles
            .iter()
            .flatten()
            .all(|&v| v < vertices.len()));
        let area: f64 = joined
            .triangles
            .iter()
            .take(3)
            .map(|&[a, b, c]| {
                cross(sub(vertices[b], vertices[a]), sub(vertices[c], vertices[a]))[2] / 2.0
            })
            .sum();
        assert!((area - 4.0).abs() < 1e-12, "the square covers {area}");
        assert_eq!(
            survey(&vertices, &joined.triangles, 1).boundary_edges,
            survey(&vertices, &triangles, 0).boundary_edges - 3,
            "the split edge pairs with the two below it"
        );
    }

    #[test]
    fn a_corner_of_another_shell_is_not_a_t_junction() {
        let vertices = vec![
            [0.0, 0.0, 0.0],
            [2.0, 0.0, 0.0],
            [0.0, 2.0, 0.0],
            [1.0, 0.0, 0.0],
            [1.0, -1.0, 0.0],
            [3.0, -1.0, 0.0],
        ];
        let triangles = vec![[0, 1, 2], [3, 4, 5]];

        assert!(join_t_junctions(&vertices, &triangles).is_none());
    }

    #[test]
    fn a_corner_off_the_edge_by_more_than_the_tolerance_is_left_alone() {
        let (mut vertices, triangles) = square_and_a_corner_on_its_edge();
        vertices[4][1] = -2.0 * T_JUNCTION_TOLERANCE_MM;

        assert!(join_t_junctions(&vertices, &triangles).is_none());
    }

    #[test]
    fn a_survey_tells_holes_from_flipped_and_crowded_edges() {
        // A tetrahedron with one face missing: one loop of three edges.
        let vertices = vec![
            [0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0],
            [0.0, 1.0, 0.0],
            [0.0, 0.0, 1.0],
        ];
        let open = vec![[0, 2, 1], [0, 1, 3], [1, 2, 3]];

        let s = survey(&vertices, &open, 0);

        assert_eq!(
            (
                s.open_edges,
                s.boundary_edges,
                s.boundary_loops,
                s.open_chains
            ),
            (3, 3, 1, 0)
        );
        assert_eq!((s.non_manifold_edges, s.flipped_edges, s.shells), (0, 0, 1));

        let mut flipped = open.clone();
        flipped.push([0, 3, 2]);
        flipped[2] = [1, 3, 2];
        let s = survey(&vertices, &flipped, 0);
        assert!(s.flipped_edges > 0, "{s:?}");

        let mut crowded = open.clone();
        crowded.push([0, 2, 3]);
        crowded.push([0, 3, 2]);
        let s = survey(&vertices, &crowded, 0);
        assert!(s.non_manifold_edges > 0, "{s:?}");
    }

    #[test]
    fn the_text_names_only_what_is_there() {
        let s = OpenMesh {
            open_edges: 2641,
            boundary_edges: 891,
            boundary_loops: 12,
            open_chains: 131,
            non_manifold_edges: 842,
            flipped_edges: 1,
            shells: 33,
            ..OpenMesh::default()
        };

        assert_eq!(
            s.to_string(),
            "2641 edges have no single partner — 891 edges border holes (12 closed loops, \
             131 open chains), 842 edges have three or more faces, 1 pair of faces disagrees \
             on direction; 33 separate shells"
        );
    }
}
