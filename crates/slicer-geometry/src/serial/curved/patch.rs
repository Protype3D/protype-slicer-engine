//! Connected surface windows. No tolerance welding and no spatial searches
//! over the whole mesh after the first hit.
use super::{Frame, EDGE};
use crate::serial::vertex_key;
use crate::TriangleMesh;
use manifold_rust::linalg::{cross, dot, length, normalize, Vec3};
use std::collections::HashMap;

struct Face {
    points: [Vec3; 3],
    normal: Vec3,
    neighbours: [usize; 3],
}

pub(super) struct Surface {
    faces: Vec<Face>,
    // Reuse storage between BFS passes. Clearing a mesh-sized bitset for
    // every step costs more than visiting the handful of faces in a window.
    visited: Vec<usize>,
    generation: usize,
    queue: Vec<usize>,
}

pub(super) struct Patch {
    pub normal: Vec3,
    pub projected: f64,
    pub zmin: f64,
    pub zmax: f64,
    pub steep_fraction: f64,
    pub min_cos: f64,
    pub faces: Vec<usize>,
}

impl Surface {
    pub fn new(mesh: &TriangleMesh, region: Option<(Vec3, f64)>) -> Self {
        let mut faces = Vec::<Face>::new();
        let mut edges = HashMap::<_, (usize, usize)>::new();
        let mut vertices = HashMap::new();
        for tri in &mesh.triangles {
            if let Some((c, r)) = region {
                let mut dist = 0.;
                for i in 0..3 {
                    let [a, b, d] = tri.map(|v| v[i] - c[i]);
                    let gap = a.min(b).min(d).max(-a.max(b).max(d)).max(0.);
                    dist += gap * gap;
                }
                if dist > r * r {
                    continue;
                }
            }
            let points = tri.map(Vec3::from);
            let [a, b, c] = points;
            let n = cross(b - a, c - a);
            if length(n) == 0. {
                continue;
            }
            let indices = tri.each_ref().map(|pt| {
                let id = vertices.len() as u32;
                *vertices.entry(vertex_key(pt)).or_insert(id)
            });
            let id = faces.len();
            let mut neighbours = [usize::MAX; 3];
            for i in 0..3 {
                let (u, v) = (indices[i], indices[(i + 1) % 3]);
                if let Some((other, side)) = edges.remove(&(v, u)) {
                    faces[other].neighbours[side] = id;
                    neighbours[i] = other;
                } else {
                    edges.insert((u, v), (id, i));
                }
            }
            faces.push(Face {
                points,
                normal: normalize(n),
                neighbours,
            });
        }
        Self {
            visited: vec![0; faces.len()],
            generation: 0,
            queue: vec![],
            faces,
        }
    }

    pub fn samples(&self, count: usize) -> Vec<(usize, Vec3, Vec3)> {
        let mut total = 0.;
        let areas: Vec<_> = self
            .faces
            .iter()
            .map(|face| {
                let [a, b, c] = face.points;
                total += length(cross(b - a, c - a)) * 0.5;
                total
            })
            .collect();
        let mut seed = 0x5391_31a7_u32;
        let mut random = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            f64::from(seed) / 4294967296.
        };
        (0..count)
            .map(|k| {
                let target = (k as f64 + random()) * total / count as f64;
                let id = areas.partition_point(|&v| v < target);
                let face = &self.faces[id];
                let [a, b, c] = face.points;
                let (r, s) = (random().sqrt(), random());
                (id, a * (1. - r) + (b * (1. - s) + c * s) * r, face.normal)
            })
            .collect()
    }

    // Orthogonal ray in both directions. During the walk, the preceding
    // connected patch contains the next point, even on a coarse triangle.
    pub fn project(
        &self,
        c: Vec3,
        n: Vec3,
        ids: impl Iterator<Item = usize>,
        limit: f64,
    ) -> Result<(usize, Vec3), String> {
        let mut best = None;
        let mut nearest = limit;
        for i in ids {
            let face = &self.faces[i];
            let cosine = dot(face.normal, n);
            if cosine <= 0. {
                continue;
            }
            let [a, b, d] = face.points;
            let z = dot(a - c, face.normal) / cosine;
            if z.abs() > nearest {
                continue;
            }
            let point = c + n * z;
            let v = point - a;
            let area = dot(cross(b - a, d - a), face.normal);
            let x = dot(cross(v, d - a), face.normal);
            let y = dot(cross(b - a, v), face.normal);
            let eps = area * 1e-9;
            if x >= -eps && y >= -eps && x + y <= area + eps {
                nearest = z.abs();
                best = Some((i, point));
            }
        }
        best.ok_or_else(|| EDGE.into())
    }

    pub fn start(&self, c: Vec3, n: Vec3, p: f64) -> Result<(usize, Vec3), String> {
        self.project(c, n, 0..self.faces.len(), p / 2.)
    }

    pub fn patch(&mut self, frame: Frame, hu: f64, hv: f64) -> Result<Patch, String> {
        self.generation += 1;
        self.queue.clear();
        self.queue.push(frame.face);
        self.visited[frame.face] = self.generation;
        let mut patch = Patch {
            normal: Vec3::default(),
            projected: 0.,
            zmin: f64::INFINITY,
            zmax: f64::NEG_INFINITY,
            steep_fraction: 0.,
            min_cos: 1.,
            faces: vec![],
        };
        let mut area = 0.;
        let mut cursor = 0;
        while cursor < self.queue.len() {
            let id = self.queue[cursor];
            cursor += 1;
            let face = &self.faces[id];
            let mut polygon = [Vec3::default(); 7];
            let mut tmp = polygon;
            polygon[..3].copy_from_slice(&face.points.map(|v| frame.local(v)));
            let mut count = 3;
            for (axis, bound) in [(0, hu), (0, -hu), (1, hv), (1, -hv)] {
                count = clip(&polygon[..count], &mut tmp, axis, bound);
                if count < 3 {
                    break;
                }
                std::mem::swap(&mut polygon, &mut tmp);
            }
            if count < 3 {
                continue;
            }
            let poly = &polygon[..count];
            let mut sum = Vec3::default();
            for pair in poly[1..].windows(2) {
                sum += cross(pair[0] - poly[0], pair[1] - poly[0]);
            }
            let weight = length(sum) * 0.5;
            if weight < hu * hv * 1e-14 {
                continue;
            }
            let cos = dot(face.normal, frame.n);
            // A vertical rim or return face is a boundary, not a way to
            // walk through a hole to the rear of the part.
            if cos <= 0. {
                return Err(EDGE.into());
            }
            patch.min_cos = patch.min_cos.min(cos);
            patch.projected += sum.z.abs() * 0.5;
            area += weight;
            if cos < 40f64.to_radians().cos() {
                patch.steep_fraction += weight;
            }
            patch.normal += face.normal * weight;
            for v in poly {
                patch.zmin = patch.zmin.min(v.z);
                patch.zmax = patch.zmax.max(v.z);
            }
            patch.faces.push(id);
            for &next in &face.neighbours {
                if next != usize::MAX && self.visited[next] != self.generation {
                    self.visited[next] = self.generation;
                    self.queue.push(next);
                }
            }
        }
        if area == 0. {
            return Err(EDGE.into());
        }
        patch.normal = normalize(patch.normal);
        patch.steep_fraction /= area;
        Ok(patch)
    }
}

// Sutherland–Hodgman. A convex triangle gains at most one vertex per
// half-plane. Strict crossings avoid duplicating vertices on the boundary.
fn clip(poly: &[Vec3], out: &mut [Vec3; 7], axis: usize, bound: f64) -> usize {
    let side = |v: Vec3| (v[axis] - bound) * bound.signum();
    let mut a = poly[poly.len() - 1];
    let mut da = side(a);
    let mut len = 0;
    for &b in poly {
        let db = side(b);
        if (da < 0. && db > 0.) || (da > 0. && db < 0.) {
            out[len] = a + (b - a) * (da / (da - db));
            len += 1;
        }
        if db <= 0. {
            out[len] = b;
            len += 1;
        }
        a = b;
        da = db;
    }
    len
}
