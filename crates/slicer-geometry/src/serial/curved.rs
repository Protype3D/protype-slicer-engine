//! Walk one connected sheet, then cut each glyph in its own transported frame.
mod patch;
use super::{finish, raster, Engraving, PlacementCandidate, SerialMark, SerialSurface};
use crate::TriangleMesh;
use manifold_rust::linalg::{cross, dot, length, normalize, Mat3x4, Vec3};
use manifold_rust::manifold::Manifold;
use manifold_rust::types::{Error, MeshGL64, OpType};
use patch::Surface;

const EDGE: &str =
    "The curved label does not fit: the surface ends, has an opening or a sharp edge under it";
const BEND: &str =
    "The curved label does not fit: the surface bends too sharply for this character size";
const OVERLAP: &str = "The curved label does not fit: the characters would overlap";
const THIN: &str = "The curved label does not fit: the remaining wall is too thin";

#[derive(Clone, Copy)]
struct Frame {
    c: Vec3,
    n: Vec3,
    t: Vec3,
    face: usize,
}

impl Frame {
    fn up(self) -> Vec3 {
        cross(self.n, self.t)
    }

    fn local(self, v: Vec3) -> Vec3 {
        let d = v - self.c;
        Vec3::new(dot(d, self.t), dot(d, self.up()), dot(d, self.n))
    }

    fn matrix(self) -> Mat3x4 {
        Mat3x4::from_cols(self.t, self.up(), self.n, self.c)
    }

    fn turn(self, n: Vec3) -> Self {
        // Minimal rotation taking the old normal to n, applied to t.
        let t = self.t - (self.n + n) * (dot(self.t, n) / (1. + dot(self.n, n)));
        Self {
            n,
            t: normalize(t - n * dot(t, n)),
            ..self
        }
    }

    fn window(self, p: f64, pad: f64, lo: f64, hi: f64) -> Manifold {
        Manifold::cube(
            Vec3::new(5. * p + 2. * pad, 7. * p + 2. * pad, hi - lo),
            true,
        )
        .translate(Vec3::new(0., 0., (hi + lo) / 2.))
        .transform(&self.matrix())
    }
}

pub(super) struct Letter {
    frame: Frame,
    low: f64,
    high: f64,
    /// Cosine of the steepest slope under the glyph.
    slope: f64,
}

fn letter(surface: &mut Surface, frame: Frame, p: f64) -> Result<Letter, String> {
    let (u, v) = (2.5 * p, 3.5 * p);
    let frame = frame.turn(surface.patch(frame, u, v)?.normal);
    let patch = surface.patch(frame, u, v)?;
    if (patch.projected / (4. * u * v) - 1.).abs() > 0.001 || patch.min_cos < 0.5 {
        return Err(EDGE.into());
    }
    if patch.steep_fraction > 0.05 {
        return Err(BEND.into());
    }
    // Check the half-cell margin for breaks only. Together the margins
    // cover the inter-letter gap. Wall and bend limits concern the actual
    // glyph rectangle, so the margin does not enlarge the cutting prism.
    let margin = surface.patch(frame, 3. * p, 4. * p)?;
    if (margin.projected / (48. * p * p) - 1.).abs() > 0.001 || margin.min_cos < 0.5 {
        return Err(EDGE.into());
    }
    Ok(Letter {
        frame,
        low: patch.zmin,
        high: patch.zmax,
        // Steeper facets are the few that `steep_fraction` tolerates.
        slope: patch.min_cos.max(40f64.to_radians().cos()),
    })
}

fn walk(
    surface: &mut Surface,
    start: Frame,
    mark: &SerialMark,
) -> Result<(Vec<Letter>, f64), String> {
    let p = mark.height_mm / 7.;
    let half = mark.serial.len() / 2;
    let stride = if mark.layout.is_row() { 6 } else { 8 };
    let mut letters = Vec::with_capacity(2 * half);
    for sign in [-1., 1.] {
        let mut frame = start;
        for step in 1..=(half * stride - stride / 2) {
            let patch = surface.patch(frame, 2.5 * p, 2.5 * p)?;
            frame = frame.turn(patch.normal);
            let dir = if mark.layout.is_row() {
                frame.t
            } else {
                -frame.up()
            } * sign;
            let mut run = p;
            // Adjust the tangential prediction, keeping the corrected
            // endpoint on a real triangle. Chord length, not UV distance,
            // determines spacing on coarse tessellations.
            for iteration in 0..8 {
                let (face, c) = surface.project(
                    frame.c + dir * run,
                    frame.n,
                    patch.faces.iter().copied(),
                    p,
                )?;
                let chord = length(c - frame.c);
                if (chord - p).abs() < p * 1e-5 {
                    frame = Frame { face, c, ..frame };
                    break;
                }
                if iteration == 7 {
                    return Err(BEND.into());
                }
                run *= p / chord;
            }
            if step % stride == stride / 2 {
                letters.push(letter(surface, frame, p)?);
            }
        }
        if sign < 0. {
            letters.reverse();
        }
    }

    let mut score = 0.;
    for pair in letters.windows(2) {
        let (a, b) = (pair[0].frame, pair[1].frame);
        let angle = dot(a.n, b.n).clamp(-1., 1.).acos();
        score += angle;
        if angle > 50f64.to_radians()
            || (dot(b.n - a.n, b.c - a.c) > 0.
                && p - 2. * mark.depth_mm * (angle / 2.).tan() < p / 2.)
        {
            return Err(BEND.into());
        }
    }
    Ok((letters, score))
}

impl Letter {
    /// Material needed along the glyph's normal. The wall is asked for across
    /// the surface, and on a slope that is shorter than along the normal.
    fn reach(&self, mark: &SerialMark) -> f64 {
        mark.depth_mm + mark.min_wall_mm / self.slope
    }
    fn neighbourhood(&self, mark: &SerialMark) -> Manifold {
        let p = mark.height_mm / 7.;
        let depth = self.reach(mark);
        self.frame.window(
            p,
            p / 2.,
            self.low - depth - 0.2 - p,
            self.high + 1.5 * p + depth,
        )
    }
    fn cutter(
        &self,
        source: &Manifold,
        character: u8,
        mark: &SerialMark,
    ) -> Result<Manifold, String> {
        let p = mark.height_mm / 7.;
        let d = mark.depth_mm;
        let depth = self.reach(mark);
        let w = depth - d;
        let lo = self.low - depth - 0.2;
        let hi = self.high + p / 2.;
        // The shifted copy must still cover the whole inspection interval.
        // Keep all artificial side and end caps outside both operations.
        let local = source.intersection(&self.neighbourhood(mark));
        let occupied = local.intersection(&self.frame.window(p, 0., lo, hi));
        // What a shift by `by` uncovers. Under one sheet each normal ray adds
        // exactly `by`, whatever the local top height.
        let shed = |by: f64| occupied.difference(&local.translate(self.frame.n * (-by)));
        let wall = shed(depth);
        let expected = 35. * p * p * depth;
        if local.status() != Error::NoError
            || occupied.status() != Error::NoError
            || wall.status() != Error::NoError
            || wall.volume() > expected * 1.001
        {
            return Err(EDGE.into());
        }
        if wall.volume() < expected * 0.999 {
            return Err(THIN.into());
        }
        // A gap right under a skin returns in the shifted copy and makes up
        // for its own loss. A shift thinner than any wall counts the sheets.
        let skin = (d / 2.).min(0.02);
        let sheets = shed(skin);
        if sheets.status() != Error::NoError || sheets.volume() > 35. * p * p * skin * 1.001 {
            return Err(THIN.into());
        }

        // Subtract the translated solid from a straight raster prism.
        // Its newly exposed floor follows the actual facets at depth d.
        let z = self.low - d - w / 2.;
        let height = self.high + p / 4. - z;
        let mut blocks = vec![];
        raster(character, |x, y, width, h| {
            blocks.push(
                Manifold::cube(Vec3::new(width, h, height), false).translate(Vec3::new(
                    x - 2.5,
                    3.5 - y - h,
                    z,
                )),
            );
        });
        let prism = Manifold::batch_boolean(&blocks, OpType::Add)
            .scale(Vec3::new(p, p, 1.))
            .transform(&self.frame.matrix());
        let cutter = prism.difference(&local.translate(self.frame.n * (-d)));
        if cutter.status() != Error::NoError || cutter.is_empty() {
            return Err(EDGE.into());
        }
        Ok(cutter)
    }
}

fn cut(source: &Manifold, mark: &SerialMark, letters: &[Letter]) -> Result<Engraving, String> {
    // On scans, clip the source to the union bounds once. Otherwise each
    // of the 6 or 14 local booleans traverses the full million-face solid.
    let crop = if source.num_tri() > 20_000 {
        let bounds = letters
            .iter()
            .fold(manifold_rust::types::Box::new(), |b, l| {
                b.union_box(&l.neighbourhood(mark).bounding_box())
            });
        let window = Manifold::cube(bounds.size() + Vec3::splat(mark.height_mm / 7.), true)
            .translate(bounds.center());
        Some(source.intersection(&window))
    } else {
        None
    };
    let mut cutters = Vec::<Manifold>::new();
    for (letter, c) in letters.iter().zip(mark.serial.bytes()) {
        let cutter = letter.cutter(crop.as_ref().unwrap_or(source), c, mark)?;
        for other in &cutters {
            if cutter
                .bounding_box()
                .does_overlap_box(&other.bounding_box())
            {
                let overlap = cutter.intersection(other);
                if overlap.status() != Error::NoError || !overlap.is_empty() {
                    return Err(OVERLAP.into());
                }
            }
        }
        cutters.push(cutter);
    }
    // Disjoint by construction. Assign a fresh provenance ID even to the
    // copied floor, whose triangles otherwise refer back to the source.
    let cutter = Manifold::compose(&cutters).as_original();
    finish(source, &cutter, mark, Some(letters))
}

pub(super) fn engrave(
    mesh: &TriangleMesh,
    source: &Manifold,
    mark: &SerialMark,
) -> Result<Engraving, String> {
    let p = mark.height_mm / 7.;
    let radius = mark.width_mm().max(mark.total_height_mm()) / 2.
        + 6. * p
        + mark.depth_mm
        + mark.min_wall_mm;
    let origin = mark.origin.into();
    let mut surface = Surface::new(mesh, Some((origin, radius)));
    let n = normalize(mark.normal.into());
    let t = Vec3::from(mark.tangent);
    let (face, c) = surface.start(origin, n, p)?;
    let (letters, _) = walk(
        &mut surface,
        Frame {
            c,
            n,
            t: normalize(t - n * dot(n, t)),
            face,
        },
        mark,
    )?;
    cut(source, mark, &letters)
}

pub(super) fn mask(
    output: &MeshGL64,
    cutter: i32,
    mesh: &TriangleMesh,
    letters: &[Letter],
    mark: &SerialMark,
) -> Vec<bool> {
    let mut mask = vec![false; mesh.triangles.len()];
    let p = mark.height_mm / 7.;
    let eps = (mark.origin.iter().fold(1_f64, |m, v| m.max(v.abs())) * f32::EPSILON as f64 * 2.)
        .max(0.0001)
        .min(mark.depth_mm / 100.);
    // The difference keeps cutter faces only where they are INSIDE the
    // original solid. This is an exact below-surface test even on noisy
    // meshes and excludes every re-triangulated source facet at the rim.
    for (&id, run) in output
        .run_original_id
        .iter()
        .zip(output.run_index.windows(2))
    {
        if id != cutter as u32 {
            continue;
        }
        let range = run[0] as usize / 3..run[1] as usize / 3;
        for (blocked, triangle) in mask[range.clone()].iter_mut().zip(&mesh.triangles[range]) {
            *blocked = letters.iter().any(|letter| {
                triangle.iter().all(|v| {
                    let q = letter.frame.local((*v).into());
                    q.x.abs() <= 2.5 * p + eps
                        && q.y.abs() <= 3.5 * p + eps
                        && q.z >= letter.low - mark.depth_mm - eps
                        && q.z <= letter.high + eps
                })
            });
        }
    }
    mask
}

fn horizontal(n: Vec3) -> Vec3 {
    if n.z.abs() < 0.9 {
        normalize(Vec3::new(-n.y, n.x, 0.))
    } else {
        normalize(Vec3::new(1., 0., 0.) - n * n.x)
    }
}

pub(super) fn append_candidates(
    mesh: &TriangleMesh,
    source: &Manifold,
    mut mark: SerialMark,
    result: &mut Vec<PlacementCandidate>,
) {
    let p = mark.height_mm / 7.;
    // Share adjacency across the area-stratified starts. Each walk still
    // visits only connected, clipped windows near its own start.
    let mut surface = Surface::new(mesh, None);
    mark.surface = SerialSurface::Curved;
    let mut choices = vec![];
    for (face, c, n) in surface.samples(200) {
        let Ok(patch) = surface.patch(
            Frame {
                face,
                c,
                n,
                t: horizontal(n),
            },
            2.5 * p,
            2.5 * p,
        ) else {
            continue;
        };
        let n = patch.normal;
        let t = horizontal(n);
        let frame = Frame { face, c, n, t };
        if let Ok((letters, score)) = walk(&mut surface, frame, &mark) {
            // A whole flat sheet already represented by a planar choice
            // does not need another set of labels at random offsets.
            if letters
                .iter()
                .all(|l| dot(n, l.frame.n) > 1. - 1e-10 && l.high - l.low < 1e-6)
                && result.iter().any(|r| {
                    dot(n, r.normal.into()) > 0.99999
                        && dot(c - Vec3::from(r.origin), n).abs() < 1e-4
                })
            {
                continue;
            }
            choices.push((score, frame));
        }
    }
    drop(surface);
    choices.sort_by(|a, b| a.0.total_cmp(&b.0));
    // Every accepted choice includes a real STL and an exact weld check.
    // Bound repeated serialization on scans, leaving room for flat results.
    let limit = (result.len() + (2_000_000 / mesh.triangles.len()).max(2)).min(12);
    for (_, frame) in choices.into_iter().take(24) {
        if result.iter().any(|r| {
            length(Vec3::from(r.origin) - frame.c) < mark.height_mm
                && dot(frame.n, r.normal.into()) > 0.99
        }) {
            continue;
        }
        mark.origin = frame.c.into();
        mark.normal = frame.n.into();
        mark.tangent = frame.t.into();
        // Repeat the exact click path, including the initial ray hit and
        // normalization of the published axes. Only the solid is reused.
        if mark.validate().is_err() || engrave(mesh, source, &mark).is_err() {
            continue;
        }
        result.push(PlacementCandidate {
            surface: SerialSurface::Curved,
            id: format!("curved-{}", result.len() + 1),
            origin: mark.origin,
            normal: mark.normal,
            tangent: mark.tangent,
            width_mm: mark.width_mm(),
            height_mm: mark.total_height_mm(),
            area_mm2: mark.width_mm() * mark.total_height_mm(),
        });
        if result.len() == limit {
            break;
        }
    }
}

#[cfg(test)]
mod tests;
