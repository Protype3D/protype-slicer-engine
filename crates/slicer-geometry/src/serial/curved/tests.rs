use super::*;
use crate::serial::{self, candidates_with_options, engrave_with_options, SerialLayout};
use std::f64::consts::{PI, TAU};

fn mark(r: f64) -> SerialMark {
    SerialMark {
        surface: SerialSurface::Curved,
        serial: "A7C42F".into(),
        layout: SerialLayout::Row,
        origin: [r, 0., 0.],
        normal: [1., 0., 0.],
        tangent: [0., 1., 0.],
        height_mm: 3.5,
        depth_mm: 0.4,
        min_wall_mm: 1.,
    }
}

// Adjacent triangles share the same formula, including the seam and poles.
// Round once to STL precision so volume tests do not measure f64 -> f32 loss.
fn lathe(n: usize, rings: usize, profile: impl Fn(usize, usize) -> (f64, f64)) -> TriangleMesh {
    let at = |i: usize, j: usize| {
        let i = i % n;
        let (r, z) = profile(i, j);
        let theta = TAU * i as f64 / n as f64;
        [r * theta.cos(), r * theta.sin(), z].map(|v| v as f32 as f64)
    };
    let mut tris = Vec::with_capacity(n * rings * 2);
    for j in 0..rings - 1 {
        for i in 0..n {
            let (a, b, c, d) = (at(i, j), at(i + 1, j), at(i + 1, j + 1), at(i, j + 1));
            if a != b {
                tris.push([a, b, c]);
            }
            if c != d {
                tris.push([a, c, d]);
            }
        }
    }
    TriangleMesh::new(tris)
}

fn tube(n: usize, r: f64, inner: f64) -> TriangleMesh {
    lathe(n, 5, |_, j| {
        [
            (inner, -20.),
            (r, -20.),
            (r, 20.),
            (inner, 20.),
            (inner, -20.),
        ][j]
    })
}
fn sphere(n: usize, noise: f64) -> TriangleMesh {
    lathe(n, n / 2 + 1, |i, j| {
        if j == 0 {
            return (0., -30.);
        }
        if j == n / 2 {
            return (0., 30.);
        }
        let phi = TAU * j as f64 / n as f64 - PI / 2.;
        let code = ((i + n * j) as u32).wrapping_mul(2654435761);
        let r = 30. + noise * (2. * f64::from(code ^ (code >> 16)) / f64::from(u32::MAX) - 1.);
        (r * phi.cos(), r * phi.sin())
    })
}

fn check(mesh: &TriangleMesh, m: &SerialMark) -> TriangleMesh {
    let output = engrave_with_options(mesh, m, false).unwrap();
    assert_eq!(output.surface, SerialSurface::Curved);
    let stl = TriangleMesh::from_stl_bytes(&output.stl).unwrap();
    assert_eq!(stl.triangles.len(), output.recess.len());
    assert!(output.recess.contains(&true));
    assert!(output.recess.contains(&false));
    let removed = mesh.volume_mm3() - stl.volume_mm3();
    let expected = m.cutter().volume() * m.depth_mm / (m.depth_mm + 0.05);
    assert!(
        (removed / expected - 1.).abs() < 0.005,
        "removed {removed}, expected {expected}"
    );
    assert_eq!(
        crate::mesh::count_unpaired(
            stl.triangles
                .iter()
                .map(|t| t.each_ref().map(serial::vertex_key))
        ),
        0
    );
    stl
}

#[test]
fn cylinder_rows_column_and_pitch() {
    for n in [32, 256] {
        let mesh = tube(n, 20., 0.);
        for (angle, layout) in [
            (0f64, SerialLayout::Row),
            (90., SerialLayout::Row),
            (30., SerialLayout::Row),
            (0., SerialLayout::Column),
        ] {
            let a = angle.to_radians();
            let m = SerialMark {
                tangent: [0., a.cos(), a.sin()],
                layout,
                ..mark(20.)
            };
            let stl = check(&mesh, &m);
            assert_eq!(mesh.bounds(), stl.bounds());
            let mut s = Surface::new(&mesh, None);
            let n = m.normal.into();
            let (face, c) = s.start(m.origin.into(), n, 0.5).unwrap();
            let (letters, _) = walk(
                &mut s,
                Frame {
                    face,
                    c,
                    n,
                    t: m.tangent.into(),
                },
                &m,
            )
            .unwrap();
            for pair in letters.windows(2) {
                let a = pair[0].frame.c;
                let b = pair[1].frame.c;
                let arc = 20. * (b.y.atan2(b.x) - a.y.atan2(a.x));
                let pitch = if layout.is_row() {
                    3.
                } else {
                    assert!(a.z > b.z);
                    4.
                };
                assert!((arc.hypot(b.z - a.z) / pitch - 1.).abs() < 0.02);
            }
        }
    }
}

#[test]
fn noisy_sphere() {
    let mesh = sphere(452, 0.03);
    assert!(mesh.triangles.len() >= 200_000);
    check(&mesh, &mark(30.));
}

#[test]
#[ignore = "large release timing fixture"]
fn benchmark_curved() {
    let mesh = sphere(848, 0.03);
    let m = mark(30.);
    assert!(mesh.triangles.len() >= 700_000);
    let start = std::time::Instant::now();
    serial::engrave(&mesh, &m).unwrap();
    eprintln!(
        "{} triangles, engrave {:?}",
        mesh.triangles.len(),
        start.elapsed()
    );
    let start = std::time::Instant::now();
    let found = candidates_with_options(
        &mesh,
        m.height_mm,
        m.depth_mm,
        m.min_wall_mm,
        m.layout,
        true,
    )
    .unwrap();
    eprintln!("{} candidates {:?}", found.len(), start.elapsed());
    assert!(!found.is_empty());
}

#[test]
fn sphere_cone_inner_wall_and_tangent_fillet() {
    check(&sphere(96, 0.), &mark(30.));
    let cone = lathe(128, 4, |_, j| {
        [(0., -20.), (25., -20.), (15., 20.), (0., 20.)][j]
    });
    check(
        &cone,
        &SerialMark {
            normal: normalize(Vec3::new(1., 0., 0.25)).into(),
            ..mark(20.)
        },
    );
    let inner = SerialMark {
        normal: [-1., 0., 0.],
        tangent: [0., -1., 0.],
        ..mark(20.)
    };
    check(&tube(128, 24., 20.), &inner);
    // Straight tangent section (y < 0), followed by an R20 quarter arc.
    let mut fillet = tube(128, 20., 0.);
    for v in fillet.triangles.iter_mut().flatten() {
        if v[1] < 0. && v[0] > 0. {
            v[0] = 20.;
        }
    }
    check(&fillet, &mark(20.));
}

fn as_mesh(solid: &Manifold) -> TriangleMesh {
    TriangleMesh::from_stl_bytes(&crate::stl::to_binary_stl(solid)).unwrap()
}

#[test]
fn flat_equivalence_and_refusals() {
    let block = Manifold::cube(Vec3::new(40., 40., 40.), true);
    let mesh = as_mesh(&block);
    let m = mark(20.);
    let flat = SerialMark {
        surface: SerialSurface::Flat,
        ..m.clone()
    };
    let a = TriangleMesh::from_stl_bytes(&serial::engrave(&mesh, &flat).unwrap()).unwrap();
    let b = check(&mesh, &m);
    assert!((a.volume_mm3() - b.volume_mm3()).abs() < 1e-3);
    let reject = |mesh: &TriangleMesh, m: &SerialMark, error: &str| {
        assert_eq!(serial::engrave(mesh, m).unwrap_err(), error)
    };
    reject(
        &mesh,
        &SerialMark {
            origin: [20., 15., 0.],
            ..m.clone()
        },
        "The curved label does not fit: the surface ends, has an opening or a sharp edge under it",
    );
    let hole = Manifold::cube(Vec3::new(45., 0.7, 0.7), true).translate(Vec3::new(0., 1.5, 0.6));
    reject(
        &as_mesh(&block.difference(&hole)),
        &m,
        "The curved label does not fit: the surface ends, has an opening or a sharp edge under it",
    );
    reject(
        &tube(128, 3., 0.),
        &mark(3.),
        "The curved label does not fit: the surface bends too sharply for this character size",
    );
    reject(
        &tube(128, 20., 19.),
        &m,
        "The curved label does not fit: the remaining wall is too thin",
    );
    let r = 36. / TAU;
    let wrapped = SerialMark {
        serial: "S-888888888888".into(),
        ..mark(r)
    };
    reject(
        &tube(128, r, 0.),
        &wrapped,
        "The curved label does not fit: the characters would overlap",
    );
}

#[test]
fn a_gap_right_under_a_skin_is_not_a_wall() {
    // The gap comes back once more in the shifted copy, so the volume alone
    // reads a full wall and the cut would open the gap.
    let block = Manifold::cube(Vec3::new(40., 40., 40.), true);
    let slot = Manifold::cube(Vec3::new(0.05, 30., 30.), true).translate(Vec3::new(19.875, 0., 0.));
    let sleeve = TriangleMesh::new(
        [tube(128, 20., 19.9), tube(128, 19.85, 0.)]
            .into_iter()
            .flat_map(|mesh| mesh.triangles)
            .collect(),
    );
    for mesh in [as_mesh(&block.difference(&slot)), sleeve] {
        assert_eq!(
            serial::engrave(&mesh, &mark(20.)).map(drop).unwrap_err(),
            "The curved label does not fit: the remaining wall is too thin"
        );
    }
}

#[test]
fn the_wall_is_measured_across_a_slope() {
    // A folded sheet with both halves tilted by 26.6 degrees.
    let fold = |thick: f64| {
        let line = [(-10., 5.), (0., 0.), (10., 5.)];
        let ring: Vec<_> = (line.iter().rev().copied())
            .chain(line.iter().map(|&(y, z)| (y, z - thick)))
            .collect();
        let at = |i: usize, x: f64| [x, ring[i % 6].0, ring[i % 6].1].map(|v| v as f32 as f64);
        let mut tris = vec![];
        for i in 0..6 {
            let (a, b, c, d) = (at(i, -20.), at(i + 1, -20.), at(i + 1, 20.), at(i, 20.));
            tris.extend([[a, b, c], [a, c, d]]);
        }
        for [i, j, k] in [[0, 1, 5], [1, 4, 5], [1, 2, 4], [2, 3, 4]] {
            tris.push([at(i, 20.), at(j, 20.), at(k, 20.)]);
            tris.push([at(i, -20.), at(k, -20.), at(j, -20.)]);
        }
        TriangleMesh::new(tris)
    };
    let m = SerialMark {
        origin: [0., 0., 0.],
        normal: [0., 0., 1.],
        tangent: [1., 0., 0.],
        ..mark(20.)
    };
    // 1.41 along the normal leaves 0.9 mm across the slope, 1.55 leaves 1.03.
    assert_eq!(
        serial::engrave(&fold(1.41), &m).map(drop).unwrap_err(),
        "The curved label does not fit: the remaining wall is too thin"
    );
    check(&fold(1.55), &m);
}

#[test]
fn mask_is_below_the_polygonal_surface_and_covers_the_floor() {
    let mesh = tube(256, 20., 0.);
    let m = mark(20.);
    let out = engrave_with_options(&mesh, &m, false).unwrap();
    let stl = TriangleMesh::from_stl_bytes(&out.stl).unwrap();
    let mut floor = 0.;
    let mut walls = 0;
    for (tri, blocked) in stl.triangles.iter().zip(out.recess) {
        let [a, b, c] = tri.map(Vec3::from);
        let centre = (a + b + c) / 3.;
        let theta = centre.y.atan2(centre.x);
        let half = PI / 256.;
        let delta = theta.rem_euclid(2. * half) - half;
        let surface = 20. * half.cos() / delta.cos();
        let depth = surface - centre.x.hypot(centre.y);
        if blocked {
            assert!(depth > 1e-6, "untouched facet {centre:?}");
            if depth > m.depth_mm - 0.002 {
                floor += length(cross(b - a, c - a)) * 0.5;
            } else {
                walls += 1;
            }
        } else if centre.z.abs() < 2. && centre.x > 17. {
            assert!(depth.abs() < 1e-5, "missing blocker {centre:?}");
        }
    }
    assert!(walls > 0);
    let ink = m.cutter().volume() / (m.depth_mm + 0.05);
    assert!((floor / ink - 1.).abs() < 0.005, "floor {floor} ink {ink}");
}

#[test]
fn curved_candidates_are_opt_in_and_reproducible() {
    for mesh in [sphere(48, 0.), tube(64, 20., 17.)] {
        let m = mark(20.);
        let find = |allow| {
            candidates_with_options(
                &mesh,
                m.height_mm,
                m.depth_mm,
                m.min_wall_mm,
                m.layout,
                allow,
            )
            .unwrap()
        };
        assert!(find(false).is_empty());
        let choices = find(true);
        assert!(!choices.is_empty() && choices.len() <= 12);
        for c in choices {
            assert_eq!(c.surface, SerialSurface::Curved);
            assert_eq!(c.area_mm2, m.width_mm() * m.total_height_mm());
            let proposed = SerialMark {
                origin: c.origin,
                normal: c.normal,
                tangent: c.tangent,
                ..m.clone()
            };
            serial::engrave(&mesh, &proposed).unwrap();
        }
    }
}
