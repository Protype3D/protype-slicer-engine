//! What an `import` node stands for by the time a tree is evaluated: a closed
//! solid made from triangles somebody else wrote.
//!
//! The bytes are the caller's to find. This crate reaches no file and no
//! project, so a tree only *names* a mesh, and whoever builds the tree reads
//! what it names into an [`Imports`] and hands that to
//! [`evaluate_with`](crate::eval::evaluate_with).
//!
//! A mesh that is not a solid is refused here rather than repaired. A boolean
//! on an open surface gives back something that looks like a part, and nothing
//! downstream can tell it from one. Pieces of a solid that touch along an edge
//! are a solid, though, only one the kernel cannot take as written, so that
//! edge is split here: see [`crate::shared_edge`]. So is a face whose corner
//! stands inside the edge of the next, a T-junction: the surface is closed, only
//! not by its edges, and it is cut again between the corners it has: see
//! [`crate::open_mesh`].
//!
//! If the mesh is still open, try the bounded repairs in [`crate::repair`] last.
//! They cancel duplicate faces, remove extra sheets on edges with three or
//! more faces and fill small planar holes within the size and area limits.
//! Beyond those limits we refuse the surface rather than guess at a patch.
//! A refusal describes the mesh before this attempt. Once the surface is
//! closed, `solid_of_surface` unites overlapping shells.

use std::collections::HashMap;

use manifold_rust::manifold::Manifold;
use manifold_rust::types::Error as KernelError;

use crate::mesh::{count_unpaired, cross, dot, TriangleMesh};
pub use crate::open_mesh::OpenMesh;
use crate::open_mesh::{join_t_junctions, survey};
use crate::repair::{repair_open_mesh, solid_of_surface, RepairReport, RepairStop};
use crate::shared_edge::{balanced, split_shared_edges};
use crate::tree::MAX_DIMENSION_MM;

/// Largest file an `import` reads. Binary STL takes 50 bytes a triangle and
/// ASCII STL about 250, so this holds [`MAX_IMPORT_TRIANGLES`] in either.
pub const MAX_IMPORT_FILE_BYTES: u64 = 256 * 1024 * 1024;

/// Most triangles imported into one tree, counted per use: a pattern of ten
/// copies costs ten times its mesh. Well inside the 90 s a client waits for
/// `geometry.build`: 524 288 triangles took 1.9 s to weld, cut and write on a
/// fully loaded M5 Max (measured 2026-10-30), and the cost grows with the mesh.
pub const MAX_IMPORT_TRIANGLES: usize = 1_000_000;

/// What an `import` node names. Two nodes naming one thing share one solid.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ImportRef {
    Path(String),
    Object(String),
}

impl std::fmt::Display for ImportRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ImportRef::Path(path) => write!(f, "{path}"),
            ImportRef::Object(id) => write!(f, "object {id}"),
        }
    }
}

/// Everything a tree imports, read.
pub type Imports = HashMap<ImportRef, ImportedSolid>;

/// Why a mesh is not a solid an `import` can stand for.
#[derive(Debug, thiserror::Error)]
pub enum ImportError {
    #[error("the mesh has no triangles")]
    Empty,
    #[error("the mesh has {count} triangles and an `import` takes at most {max}")]
    TooManyTriangles { count: usize, max: usize },
    #[error(
        "the mesh has a vertex coordinate {value}, which is not a number within \
         {MAX_DIMENSION_MM} mm of the origin"
    )]
    BadCoordinate { value: f64 },
    /// `open` is the count of directed edges without a partner, as
    /// [`TriangleMesh::unpaired_edges`] gives it; `defects` says what they are.
    #[error(
        "the mesh is not closed{}: {}, so it has no inside for a boolean to work on. \
         Repair the mesh to use it in a tree",
        if defects.joined_t_junction_edges > 0 { " after joining its T-junctions" } else { "" },
        refusal_text(defects)
    )]
    NotClosed { open: usize, defects: Box<OpenMesh> },
    #[error(
        "the mesh is inside out: its surface encloses {volume} mm³, so what it calls its inside \
         is the rest of the world. Flip its normals and import it again"
    )]
    InsideOut { volume: f64 },
    #[error("the mesh encloses no volume")]
    ZeroVolume,
    #[error("manifold reported {0:?} on the mesh, which passed every check before it")]
    Kernel(KernelError),
}

/// A closed, outward-facing solid, ready for the booleans.
pub struct ImportedSolid {
    solid: Manifold,
    t_junction_edges: usize,
    repair: RepairReport,
}

impl ImportedSolid {
    /// Weld `mesh` the way `mesh.measure` does and take it for a solid, or say
    /// why not. A mesh `mesh.measure` calls closed is one this accepts, and so
    /// is one that only a sliver the weld collapsed keeps it from calling
    /// closed: an STL rounded to `f32` can hold those. So is one whose only
    /// unpaired edges are where pieces of it touch: those come out split and
    /// [`SHARED_EDGE_GAP_MM`](crate::shared_edge::SHARED_EDGE_GAP_MM) apart.
    pub fn from_mesh(mesh: &TriangleMesh) -> Result<Self, ImportError> {
        Self::import(mesh, true)
    }

    /// [`Self::from_mesh`] without the bounded repairs of [`crate::repair`]: a
    /// mesh that stays open after the weld, the shared-edge split and the
    /// T-junction join is refused. For a mesh the daemon made itself, such as
    /// a B-rep island meshed from STEP: if that one is open, the fault is
    /// ours and a stray sheet or a patch would hide it.
    pub fn from_mesh_strict(mesh: &TriangleMesh) -> Result<Self, ImportError> {
        Self::import(mesh, false)
    }

    fn import(mesh: &TriangleMesh, repairing: bool) -> Result<Self, ImportError> {
        if mesh.is_empty() {
            return Err(ImportError::Empty);
        }
        if mesh.triangles.len() > MAX_IMPORT_TRIANGLES {
            return Err(ImportError::TooManyTriangles {
                count: mesh.triangles.len(),
                max: MAX_IMPORT_TRIANGLES,
            });
        }
        // Before welding: the weld hashes coordinates into a grid, and NaN has
        // no place on one.
        let mut coordinates = mesh.triangles.iter().flatten().flatten();
        if let Some(value) = coordinates.find(|v| !v.is_finite() || v.abs() > MAX_DIMENSION_MM) {
            return Err(ImportError::BadCoordinate { value: *value });
        }

        let (vertices, triangles) = mesh.indexed();
        let open = count_unpaired(triangles.iter().copied());
        let mut t_junction_edges = 0;
        let mut repair = RepairReport::default();
        let mut try_repair = |faces: &[[usize; 3]], joined| {
            if !repairing {
                return Err(refusal(mesh, &vertices, faces, joined, None));
            }
            repair_open_mesh(&vertices, faces)
                .map(|fixed| {
                    repair = fixed.report;
                    (fixed.vertices, fixed.triangles)
                })
                .map_err(|stop| refusal(mesh, &vertices, faces, joined, Some(stop)))
        };
        let (vertices, triangles) = if open == 0 {
            (vertices, triangles)
        } else if let Some(split) = split_shared_edges(&vertices, &triangles) {
            split
        } else if let Some(joined) = join_t_junctions(&vertices, &triangles) {
            // Splitting edges adds triangles, and the limit is on what the
            // kernel takes.
            if joined.triangles.len() > MAX_IMPORT_TRIANGLES {
                return Err(ImportError::TooManyTriangles {
                    count: joined.triangles.len(),
                    max: MAX_IMPORT_TRIANGLES,
                });
            }
            t_junction_edges = joined.edges;
            let still_open = count_unpaired(joined.triangles.iter().copied());
            if still_open == 0 {
                (vertices, joined.triangles)
            } else if let Some(split) = split_shared_edges(&vertices, &joined.triangles) {
                split
            } else {
                try_repair(&joined.triangles, joined.edges)?
            }
        } else {
            try_repair(&triangles, 0)?
        };
        if triangles.len() > MAX_IMPORT_TRIANGLES {
            return Err(ImportError::TooManyTriangles {
                count: triangles.len(),
                max: MAX_IMPORT_TRIANGLES,
            });
        }
        // Only now does this number mean anything: the divergence theorem is
        // for closed surfaces.
        let volume = if repair.is_empty() {
            mesh.volume_mm3()
        } else {
            // A missing patch or a stray sheet can change even the sign of
            // the sum on the input, particularly far from the origin.
            triangles
                .iter()
                .map(|face| {
                    let [a, b, c] = face.map(|i| vertices[i]);
                    dot(a, cross(b, c))
                })
                .sum::<f64>()
                / 6.0
        };
        if volume == 0.0 {
            return Err(ImportError::ZeroVolume);
        }
        if volume < 0.0 {
            return Err(ImportError::InsideOut { volume });
        }

        let (solid, merged) = solid_of_surface(&vertices, &triangles);
        repair.merged_shells = merged;
        match solid.status() {
            KernelError::NoError => Ok(Self {
                solid,
                t_junction_edges,
                repair,
            }),
            status => Err(ImportError::Kernel(status)),
        }
    }

    pub fn triangle_count(&self) -> usize {
        self.solid.num_tri()
    }

    /// Open edges this solid's mesh had a T-junction joined on: zero for a
    /// mesh that was closed as written.
    pub fn t_junction_edges(&self) -> usize {
        self.t_junction_edges
    }

    /// Changes to the imported surface beyond joining T-junctions.
    pub fn repair(&self) -> &RepairReport {
        &self.repair
    }

    pub(crate) fn solid(&self) -> &Manifold {
        &self.solid
    }
}

/// Keep the established text after a T-junction join. The structured
/// refusal carries the stop reason in both cases.
fn refusal_text(defects: &OpenMesh) -> String {
    if defects.joined_t_junction_edges > 0 {
        let mut counts = defects.clone();
        counts.repair_stopped = None;
        counts.to_string()
    } else {
        defects.to_string()
    }
}

/// Why a mesh that is not closed is refused: inside out when it is closed in
/// the balance of its windings and encloses less than nothing, else not closed,
/// counted by kind.
fn refusal(
    mesh: &TriangleMesh,
    vertices: &[[f64; 3]],
    triangles: &[[usize; 3]],
    joined: usize,
    stop: Option<RepairStop>,
) -> ImportError {
    // Wound inside out as a whole: round a shared edge the faces then pair
    // across the empty wedges, and nothing splits.
    if balanced(triangles) && mesh.volume_mm3() < 0.0 {
        return ImportError::InsideOut {
            volume: mesh.volume_mm3(),
        };
    }
    let mut defects = survey(vertices, triangles, joined);
    defects.repair_stopped = stop.map(|why| why.to_string());
    ImportError::NotClosed {
        open: defects.open_edges,
        defects: Box::new(defects),
    }
}
