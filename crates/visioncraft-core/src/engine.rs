//! 3DCraft's engine (`craft3d-engine`, at the tag `Cargo.toml` pins) through its public commands
//! only, in a session whose files live in memory: the colours of a part's bodies and faces by
//! 3DCraft's rule, and a `.3dcraftasm` assembly with its parts placed.
//!
//! **Colours.** Which colour a body has, and each of its faces, is 3DCraft's rule
//! (`crates/engine/src/appearance.rs` there, about a thousand lines: a body has the colour of the
//! feature that made it or, without one, of the body it was made from, and so back; a face that
//! came into its body from a coloured body keeps that colour; a face can be given a colour of its
//! own). The module is private and is not ported here: `file.export` to glTF applies it, and the
//! file is read back. Every node is a body (`extras.feature`: the id of the feature that made it),
//! every primitive in it the triangles of one name of its faces (`extras.face`) with a material
//! whose `baseColorFactor` is their colour, linear as glTF says. The mesh of that export is thrown
//! away, ours is finer ([`crate::import`]), so it is asked for at a coarse tolerance: a fiftieth
//! of the largest body.
//!
//! A material in the engine's default colour (`craft3d_render::RenderParams::default().color`,
//! what its pictures draw a body without a colour in) means *no colour* here, so a face or a body
//! without one is shown in the app's own unassigned look, as an OBJ's are. (A look someone gave
//! exactly that grey differs from the default only in a metallic or roughness a colour here does
//! not carry: it reads as no colour.)
//!
//! **Assemblies.** A `.3dcraftasm` names its instances (each with its parameters) and the mates
//! that place them. The import opens the bytes without a file system, so only the parts packed
//! into the assembly are found: an instance of a part in a file beside it is left out, with a
//! warning naming it. The engine solves the mates and places the bodies; the same export then holds the placed bodies in
//! metres with +Y up, one node per placed body named after its instance, with the face names of its
//! part, which we prefix with the instance (`<instance>/<face>`) so instances of one part stay
//! apart. Here that mesh is the model, at one tolerance for all: a thousandth of the largest
//! part's diagonal, as our own meshing takes a thousandth of each body's, with the engine's
//! angle criterion (10 degrees) beside it so small holes and thin tubes stay round in parts far
//! smaller than the largest. A body the engine cannot mesh with that criterion (a propeller's
//! blades) is meshed again without it, said in a warning.

use crate::{Body, Face, ImportError, ImportedModel};
use craft3d_engine::{Session, Workspace};
use gltf::accessor::{DataType, Dimensions};
use gltf::scene::Transform;
use serde_json::{Value, json};
use std::collections::HashMap;

/// The name the exports are written under in the session's memory.
const GLB: &str = "colours.glb";

/// The colour the engine draws a body without one in, linear.
fn plain() -> [f32; 3] {
    craft3d_render::RenderParams::default()
        .color
        .map(crate::import::srgb_to_linear)
}

/// Whether `color` is the engine's default material. The engine writes the linear value of a
/// byte of sRGB, this reads it back as `f32`: two bytes differ by at least 0.0003 there, so a
/// hundredth of that tells them apart.
fn is_plain(color: [f32; 4]) -> bool {
    let plain = plain();
    (0..3).all(|k| (color[k] - plain[k]).abs() < 3e-5)
}

/// The colours of a part by 3DCraft's rule, as its engine gave them.
#[derive(Clone, Debug, Default)]
pub(crate) struct Colours {
    /// Per (feature id, face name).
    faces: HashMap<(String, String), Option<[f32; 4]>>,
    /// Per feature id.
    bodies: HashMap<String, Option<[f32; 4]>>,
}

impl Colours {
    /// The colour of the face `face` (by persistent name) of the body the feature `feature`
    /// made: `Some(None)` when the engine draws it in its default material, `None` when its
    /// export holds no triangle of it (a face of no area at the coarse tolerance).
    pub(crate) fn face(&self, feature: &str, face: &str) -> Option<Option<[f32; 4]>> {
        self.faces
            .get(&(feature.to_string(), face.to_string()))
            .copied()
    }

    /// The body's own look by the rule: `Some(None)` for a body without a colour, `None` when the
    /// export holds nothing of it.
    pub(crate) fn body(&self, feature: &str) -> Option<Option<[f32; 4]>> {
        self.bodies.get(feature).copied()
    }
}

/// An engine session with the document `name` says it is (`x.3dcraft`, `x.3dcraftasm`: the
/// extension tells a part from an assembly) open from `bytes`, without a file.
fn open(name: &str, bytes: &[u8]) -> Result<Session, String> {
    let mut session = Session::new(Workspace::memory());
    session
        .open_bytes(name, bytes)
        .map_err(|e| e.message().to_string())?;
    Ok(session)
}

/// `file.export` with `params` to glTF (`path` is [`GLB`]), a primitive per face name: the file
/// and the command's result.
fn export(session: &mut Session, params: &Value) -> Result<(Vec<u8>, Value), String> {
    let out = session
        .execute("file.export", params)
        .map_err(|e| e.message().to_string())?;
    let bytes = session
        .take_file(GLB)
        .ok_or_else(|| format!("`file.export` wrote no {GLB}"))?;
    Ok((bytes, out))
}

/// The colours of the part in `bytes` by 3DCraft's rule, from an export at `largest / 50`
/// document units (`largest`: the largest body's diagonal). Why it could not be had, when not.
pub(crate) fn part_colours(bytes: &[u8], largest: f64) -> Result<Colours, String> {
    let mut session = open("part.3dcraft", bytes)?;
    let (glb, _) = export(
        &mut session,
        &json!({"path": GLB, "primitives": "faces", "tolerance": largest / 50.0}),
    )?;
    Ok(colours_of(&read(&glb, false)?))
}

/// The body's own look from the groups of its node: `None` where any of them is in the default
/// material (the faces without a colour of their own are drawn in the body's look, so that is
/// the body's), else the colour most of its face names share, the first met among equals.
fn body_colour(groups: &[Group]) -> Option<[f32; 4]> {
    let mut counts: Vec<([f32; 4], usize)> = Vec::new();
    for g in groups {
        let color = g.color?;
        match counts.iter_mut().find(|(c, _)| *c == color) {
            Some((_, n)) => *n += 1,
            None => counts.push((color, 1)),
        }
    }
    let mut best: Option<([f32; 4], usize)> = None;
    for (color, n) in counts {
        if best.is_none_or(|(_, m)| n > m) {
            best = Some((color, n));
        }
    }
    best.map(|(color, _)| color)
}

fn colours_of(glb: &Glb) -> Colours {
    let mut out = Colours::default();
    for node in &glb.nodes {
        if node.groups.is_empty() {
            continue;
        }
        // Two primitives of one face name (its pieces under two looks): the first is taken.
        for g in &node.groups {
            out.faces
                .entry((node.feature.clone(), g.face.clone()))
                .or_insert(g.color);
        }
        out.bodies
            .insert(node.feature.clone(), body_colour(&node.groups));
    }
    out
}

/// `F3 Roof` for an entry of `failed_features()` (`{feature, id, error, type}`).
fn label(f: &Value) -> String {
    let id = f["id"].as_str().unwrap_or_default();
    match f["feature"].as_str() {
        Some(name) if !name.is_empty() => format!("{id} {name}"),
        _ => id.to_string(),
    }
}

/// What the export and the engine say besides the mesh, as the warnings of an import.
fn report(model: &mut ImportedModel, session: &mut Session, out: &Value) {
    for (key, what) in [
        ("hiddenLeftOut", "hidden in 3DCraft and left out"),
        ("switchedOffLeftOut", "switched off in 3DCraft and left out"),
    ] {
        let names: Vec<&str> = out[key]["bodies"]
            .as_array()
            .map(|b| b.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if !names.is_empty() {
            model.warnings.push(format!("{what}: {}", names.join(", ")));
        }
    }
    model.warnings.extend(
        out["warnings"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(String::from),
    );
    for f in session.failed_features() {
        if let Some(error) = f["error"].as_str() {
            model
                .warnings
                .push(format!("feature {} failed to rebuild: {error}", label(&f)));
        }
    }
}

/// What `assembly.inspect` says went wrong with the instances of an assembly: the engine leaves
/// an instance it could not place out of the export without a word of its own.
fn placement(model: &mut ImportedModel, session: &mut Session) {
    let Ok(inspect) = session.execute("assembly.inspect", &json!({"measures": false})) else {
        return;
    };
    for failed in inspect["solve"]["failed"].as_array().into_iter().flatten() {
        let who = ["instance", "mate", "coupling"]
            .iter()
            .find_map(|k| Some((*k, failed[*k].as_str()?)));
        if let Some((what, name)) = who
            && let Some(error) = failed["error"].as_str()
        {
            model.warnings.push(format!(
                "the assembly's {what} `{name}` could not be solved: {error}"
            ));
        }
    }
    if let Some(error) = inspect["solve"]["error"].as_str() {
        model
            .warnings
            .push(format!("the assembly's mates could not be solved: {error}"));
    }
    for instance in inspect["instances"].as_array().into_iter().flatten() {
        let Some(name) = instance["name"].as_str() else {
            continue;
        };
        if let Some(error) = instance["error"].as_str() {
            model
                .warnings
                .push(format!("the instance `{name}` is left out: {error}"));
        } else if let Some(error) = instance["featureFailed"].as_str() {
            model.warnings.push(format!(
                "the instance `{name}` is left out, a feature of its part failed to build: {error}"
            ));
        }
    }
}

/// The `.3dcraftasm` assembly in `bytes`, its instances placed and meshed by the engine.
pub(crate) fn assembly(bytes: &[u8]) -> Result<ImportedModel, ImportError> {
    let mut session = open("assembly.3dcraftasm", bytes).map_err(ImportError::Engine)?;
    // The sizes of the placed bodies, from an export so coarse that it meshes little: the
    // regeneration is done and kept by the session, only the tessellation is repeated. Without
    // them (nothing was placed) the engine's own tolerance stands in.
    let coarse = json!({"path": GLB, "primitives": "faces", "tolerance": 1e6});
    // The file is in metres, the tolerance in document units (`scale`: metres per unit).
    let tolerance = export(&mut session, &coarse).ok().and_then(|(glb, out)| {
        let scale = out["scale"].as_f64()?;
        let largest = largest_diagonal(&read(&glb, true).ok()?);
        (largest.is_finite() && largest > 0.0 && scale.is_finite() && scale > 0.0)
            .then_some(largest / scale / 1000.0)
    });
    let mut params = json!({"path": GLB, "primitives": "faces"});
    if let Some(tolerance) = tolerance {
        params["tolerance"] = json!(tolerance);
        params["angle"] = json!(10);
    }
    let (glb, out, retried) = match export(&mut session, &params) {
        Ok((glb, out)) => (glb, out, None),
        Err(with_angle) if tolerance.is_some() => {
            // A body the angle criterion refuses (a propeller's blades): without it, once.
            params["angle"] = json!(0);
            let (glb, out) = export(&mut session, &params).map_err(ImportError::Engine)?;
            (glb, out, Some(with_angle))
        }
        Err(why) => return Err(ImportError::Engine(why)),
    };
    let mut model = ImportedModel::default();
    if let Some(why) = retried {
        model.warnings.push(format!(
            "meshed without the angle criterion, which 3DCraft's engine could not meet: {why}"
        ));
    }
    finish(
        model,
        &mut session,
        &read(&glb, true).map_err(ImportError::Engine)?,
        &out,
    )
}

/// The largest diagonal of the placed bodies' boxes, in metres.
fn largest_diagonal(glb: &Glb) -> f64 {
    let mut largest = 0.0f64;
    for node in &glb.nodes {
        let (mut lo, mut hi) = ([f32::INFINITY; 3], [f32::NEG_INFINITY; 3]);
        for p in node
            .groups
            .iter()
            .filter_map(|g| g.mesh.as_ref())
            .flat_map(|m| &m.positions)
        {
            for k in 0..3 {
                lo[k] = lo[k].min(p[k]);
                hi[k] = hi[k].max(p[k]);
            }
        }
        let d = (0..3)
            .map(|k| f64::from(hi[k] - lo[k]))
            .map(|c| c * c)
            .sum::<f64>()
            .sqrt();
        largest = largest.max(d);
    }
    largest
}

/// The bodies of the export as the model, then what the engine says of the rest.
fn finish(
    mut model: ImportedModel,
    session: &mut Session,
    glb: &Glb,
    out: &Value,
) -> Result<ImportedModel, ImportError> {
    let mut seen: HashMap<String, usize> = HashMap::new();
    for node in &glb.nodes {
        if node.groups.is_empty() {
            continue;
        }
        // The engine numbers the placed bodies F1, F2, ...: should an id come twice, the second
        // and later ones are told apart by an index.
        let id = match seen.get_mut(&node.feature) {
            Some(n) => {
                *n += 1;
                format!("{}#{}", node.feature, n)
            }
            None => {
                seen.insert(node.feature.clone(), 1);
                node.feature.clone()
            }
        };
        let body_index = model.bodies.len() as u32;
        let first_triangle = model.triangles.len() as u32;
        for g in &node.groups {
            if g.face.is_empty() {
                return Err(ImportError::UnnamedFace {
                    body: node.name.clone(),
                    face: model.faces.len(),
                });
            }
            let mesh = g
                .mesh
                .as_ref()
                .ok_or_else(|| ImportError::Engine("the export has no mesh".into()))?;
            let face = model.faces.len() as u32;
            // Instances of one part share its face names, and the app finds materials, photos
            // and planting by face name across the model: `<instance>/<face>`, as the engine
            // names a mate's faces, tells them apart.
            let owner = if node.name.is_empty() {
                &id
            } else {
                &node.name
            };
            model.faces.push(Face {
                name: format!("{owner}/{}", g.face),
                body: body_index,
                color: g.color,
            });
            let base = model.positions.len() as u32;
            model.positions.extend(mesh.positions.iter().copied());
            model.normals.extend(mesh.normals.iter().copied());
            for t in &mesh.triangles {
                model.triangles.push(t.map(|i| base + i));
                model.triangle_faces.push(face);
            }
        }
        let end = model.triangles.len() as u32;
        let body = Body::new(
            &model,
            (id, node.name.clone()),
            body_colour(&node.groups),
            first_triangle..end,
        );
        model.bodies.push(body);
    }
    report(&mut model, session, out);
    placement(&mut model, session);
    if model.bodies.is_empty() {
        return Err(ImportError::Engine(
            "the assembly has no body the engine could place and mesh".into(),
        ));
    }
    Ok(model)
}

// ---- reading the export ----

/// The triangles of one primitive, placed as their node's transform puts them.
struct Mesh {
    positions: Vec<[f32; 3]>,
    normals: Vec<[f32; 3]>,
    triangles: Vec<[u32; 3]>,
}

/// One primitive: the triangles of a face (by persistent name) and the colour they are drawn in.
struct Group {
    face: String,
    color: Option<[f32; 4]>,
    mesh: Option<Mesh>,
}

struct Node {
    name: String,
    feature: String,
    groups: Vec<Group>,
}

struct Glb {
    nodes: Vec<Node>,
}

/// The `extras` of a glTF object, as JSON.
fn extras(e: &gltf::json::Extras) -> Value {
    e.as_ref()
        .and_then(|raw| serde_json::from_str(raw.get()).ok())
        .unwrap_or(Value::Null)
}

/// Reads the export: every node with a mesh is a body (its `extras.feature` and name), every
/// primitive of it a face (`extras.face`) with its colour, and with `geometry` its triangles.
fn read(bytes: &[u8], geometry: bool) -> Result<Glb, String> {
    let gltf = gltf::Gltf::from_slice(bytes).map_err(|e| format!("not a glTF file: {e}"))?;
    let doc = &gltf.document;
    let blob = gltf.blob.as_deref().ok_or("the file has no binary chunk")?;
    let materials: Vec<Option<[f32; 4]>> = doc
        .materials()
        .map(|m| {
            let color = m.pbr_metallic_roughness().base_color_factor();
            // A primitive without a material has glTF's default, not the engine's: unknown.
            (m.index().is_some() && !is_plain(color)).then_some(color)
        })
        .collect();
    let scene = doc
        .default_scene()
        .or_else(|| doc.scenes().next())
        .ok_or("the file has no scene")?;
    let mut out = Glb { nodes: Vec::new() };
    // Depth first in the file's order, a parent's transform before its children's: the stack
    // takes a node's children back to front, so they come out front to back.
    let roots = scene.nodes().collect::<Vec<_>>();
    let mut stack: Vec<(gltf::Node, Mat4)> =
        roots.into_iter().rev().map(|n| (n, IDENTITY)).collect();
    while let Some((node, world)) = stack.pop() {
        // The node's own place: its transform after its parent's, for its mesh and its children.
        let own = mul(&world, &matrix(node.transform()));
        let children: Vec<gltf::Node> = node.children().collect();
        stack.extend(children.into_iter().rev().map(|c| (c, own)));
        let Some(mesh) = node.mesh() else {
            continue;
        };
        let mut groups = Vec::new();
        for p in mesh.primitives() {
            let color = p
                .material()
                .index()
                .and_then(|i| materials.get(i).copied().flatten());
            let face = extras(p.extras())["face"]
                .as_str()
                .ok_or("a primitive without the name of its face")?
                .to_string();
            let mesh = geometry.then(|| read_mesh(&p, blob, &own)).transpose()?;
            groups.push(Group { face, color, mesh });
        }
        // A node without a primitive of triangles has no mesh in the file: nothing to show.
        if groups.is_empty() {
            continue;
        }
        out.nodes.push(Node {
            name: node.name().unwrap_or_default().to_string(),
            feature: extras(node.extras())["feature"]
                .as_str()
                .ok_or("a node without the id of the feature that made its body")?
                .to_string(),
            groups,
        });
    }
    Ok(out)
}

/// The triangles of one primitive, in its node's place: the positions and normals through the
/// node's transform, the winding turned where that mirrors.
fn read_mesh(p: &gltf::Primitive, blob: &[u8], world: &Mat4) -> Result<Mesh, String> {
    let missing = |what: &str| format!("a primitive without {what}");
    use gltf::mesh::Semantic;
    let positions = floats(
        &p.get(&Semantic::Positions)
            .ok_or_else(|| missing("positions"))?,
        blob,
    )?;
    let normals = floats(
        &p.get(&Semantic::Normals)
            .ok_or_else(|| missing("normals"))?,
        blob,
    )?;
    let indices = indices(p.indices().ok_or_else(|| missing("indices"))?, blob)?;
    if normals.len() != positions.len() {
        return Err(format!(
            "a primitive with {} normals for {} positions",
            normals.len(),
            positions.len()
        ));
    }
    if indices.len() % 3 != 0 {
        return Err("a primitive whose indices are not a multiple of three".into());
    }
    if indices.iter().any(|&i| i as usize >= positions.len()) {
        return Err("a primitive with an index beyond its positions".into());
    }
    let positions: Vec<[f32; 3]> = positions.into_iter().map(|p| point(world, p)).collect();
    let normals: Vec<[f32; 3]> = normals
        .into_iter()
        .map(|n| normal(world, n))
        .collect::<Result<_, _>>()?;
    let mirror = determinant(world) < 0.0;
    let triangles: Vec<[u32; 3]> = indices
        .as_chunks::<3>()
        .0
        .iter()
        .map(|t| {
            let [a, b, c] = *t;
            if mirror { [a, c, b] } else { [a, b, c] }
        })
        .collect();
    // A normal that is nothing (zero or not finite) gets its triangle's.
    let mut mesh = Mesh {
        positions,
        normals,
        triangles,
    };
    for t in &mesh.triangles {
        let [a, b, c] = t.map(|i| mesh.positions[i as usize]);
        let n = cross(sub(b, a), sub(c, a));
        let len = n.iter().map(|c| c * c).sum::<f32>().sqrt();
        if len == 0.0 || !len.is_finite() {
            continue;
        }
        let n = n.map(|c| c / len);
        for &i in t {
            let slot = &mut mesh.normals[i as usize];
            if !slot[0].is_finite() || slot.iter().all(|c| *c == 0.0) {
                *slot = n;
            }
        }
    }
    Ok(mesh)
}

/// Where an accessor's data is: the file's binary chunk, from its view's start, with the item
/// size and stride in bytes. Checked before anything is read, where the reader would trust the
/// file: sparse, in no view, in a buffer that is not in the file, packed under its item, or
/// beyond its view or the file.
fn place(accessor: gltf::Accessor, blob: &[u8]) -> Result<(usize, usize, usize, usize), String> {
    if accessor.sparse().is_some() {
        return Err("a sparse accessor".into());
    }
    let view = accessor.view().ok_or("an accessor in no buffer view")?;
    if !matches!(view.buffer().source(), gltf::buffer::Source::Bin) {
        return Err("an accessor in a buffer that is not in the file".into());
    }
    let (item, count) = (accessor.size(), accessor.count());
    let stride = view.stride().unwrap_or(item);
    if stride < item {
        return Err(format!(
            "an accessor packed with a byte stride of {stride} under {item}"
        ));
    }
    // Checked: on a 32-bit target (wasm32) a file's numbers can overflow `usize`.
    let beyond = || "an accessor beyond its buffer view".to_string();
    let need = stride
        .checked_mul(count.saturating_sub(1))
        .and_then(|n| n.checked_add(accessor.offset()))
        .and_then(|n| n.checked_add(item))
        .ok_or_else(beyond)?;
    let end = view.offset().checked_add(need).ok_or_else(beyond)?;
    if need > view.length() || end > blob.len() {
        return Err(beyond());
    }
    Ok((view.offset() + accessor.offset(), stride, item, count))
}

/// The `[x, y, z]` floats of an accessor.
fn floats(accessor: &gltf::Accessor, blob: &[u8]) -> Result<Vec<[f32; 3]>, String> {
    if accessor.data_type() != DataType::F32 || accessor.dimensions() != Dimensions::Vec3 {
        return Err(format!(
            "an accessor of {:?} {:?}, not floating-point vectors of three",
            accessor.data_type(),
            accessor.dimensions()
        ));
    }
    let (start, stride, item, count) = place(accessor.clone(), blob)?;
    debug_assert_eq!(item, 12);
    let f32_at = |at: usize| f32::from_le_bytes(blob[at..at + 4].try_into().expect("4 bytes"));
    Ok((0..count)
        .map(|i| {
            let at = start + stride * i;
            [f32_at(at), f32_at(at + 4), f32_at(at + 8)]
        })
        .collect())
}

/// The indices of an accessor, `u16` or `u32` in the file.
fn indices(accessor: gltf::Accessor, blob: &[u8]) -> Result<Vec<u32>, String> {
    let width = match (accessor.data_type(), accessor.dimensions()) {
        (DataType::U16, Dimensions::Scalar) => 2,
        (DataType::U32, Dimensions::Scalar) => 4,
        other => return Err(format!("indices of {other:?}, not u16 or u32 scalars")),
    };
    let (start, stride, _, count) = place(accessor, blob)?;
    Ok((0..count)
        .map(|i| {
            let at = start + stride * i;
            match width {
                2 => u32::from(u16::from_le_bytes(
                    blob[at..at + 2].try_into().expect("2 bytes"),
                )),
                _ => u32::from_le_bytes(blob[at..at + 4].try_into().expect("4 bytes")),
            }
        })
        .collect())
}

// ---- node transforms ----

/// A column-major 4 by 4 matrix, as glTF's `matrix`: `m[column][row]`.
type Mat4 = [[f32; 4]; 4];

const IDENTITY: Mat4 = [
    [1.0, 0.0, 0.0, 0.0],
    [0.0, 1.0, 0.0, 0.0],
    [0.0, 0.0, 1.0, 0.0],
    [0.0, 0.0, 0.0, 1.0],
];

/// `a` after `b`: `b` applied first.
fn mul(a: &Mat4, b: &Mat4) -> Mat4 {
    let mut out = [[0.0; 4]; 4];
    for (c, col) in out.iter_mut().enumerate() {
        for (r, v) in col.iter_mut().enumerate() {
            *v = (0..4).map(|k| a[k][r] * b[c][k]).sum();
        }
    }
    out
}

/// The matrix of a node's transform: its `matrix`, or the one its translation, rotation (a
/// unit quaternion `x y z w`) and scale make.
fn matrix(t: Transform) -> Mat4 {
    match t {
        Transform::Matrix { matrix } => matrix,
        Transform::Decomposed {
            translation,
            rotation,
            scale,
        } => {
            let [x, y, z, w] = rotation;
            let [sx, sy, sz] = scale;
            [
                [
                    (1.0 - 2.0 * (y * y + z * z)) * sx,
                    2.0 * (x * y + w * z) * sx,
                    2.0 * (x * z - w * y) * sx,
                    0.0,
                ],
                [
                    2.0 * (x * y - w * z) * sy,
                    (1.0 - 2.0 * (x * x + z * z)) * sy,
                    2.0 * (y * z + w * x) * sy,
                    0.0,
                ],
                [
                    2.0 * (x * z + w * y) * sz,
                    2.0 * (y * z - w * x) * sz,
                    (1.0 - 2.0 * (x * x + y * y)) * sz,
                    0.0,
                ],
                [translation[0], translation[1], translation[2], 1.0],
            ]
        }
    }
}

/// The determinant of the upper left 3 by 3: negative where the node mirrors.
fn determinant(m: &Mat4) -> f32 {
    let a = |r: usize, c: usize| m[c][r];
    a(0, 0) * (a(1, 1) * a(2, 2) - a(1, 2) * a(2, 1))
        - a(0, 1) * (a(1, 0) * a(2, 2) - a(1, 2) * a(2, 0))
        + a(0, 2) * (a(1, 0) * a(2, 1) - a(1, 1) * a(2, 0))
}

/// A point through the matrix.
fn point(m: &Mat4, p: [f32; 3]) -> [f32; 3] {
    [0, 1, 2].map(|r| (0..3).map(|k| m[k][r] * p[k]).sum::<f32>() + m[3][r])
}

/// A normal through the matrix: the inverse transpose of the upper left 3 by 3, unit again;
/// a mirror turns it with the winding. An error where the matrix flattens space.
fn normal(m: &Mat4, n: [f32; 3]) -> Result<[f32; 3], String> {
    let a = |r: usize, c: usize| m[c][r];
    let det = determinant(m);
    if det == 0.0 || !det.is_finite() {
        return Err("a node transform that flattens its mesh".into());
    }
    let (a00, a01, a02) = (a(0, 0), a(0, 1), a(0, 2));
    let (a10, a11, a12) = (a(1, 0), a(1, 1), a(1, 2));
    let (a20, a21, a22) = (a(2, 0), a(2, 1), a(2, 2));
    let adjugate = [
        [
            a11 * a22 - a12 * a21,
            a02 * a21 - a01 * a22,
            a01 * a12 - a02 * a11,
        ],
        [
            a12 * a20 - a10 * a22,
            a00 * a22 - a02 * a20,
            a02 * a10 - a00 * a12,
        ],
        [
            a10 * a21 - a11 * a20,
            a01 * a20 - a00 * a21,
            a00 * a11 - a01 * a10,
        ],
    ];
    // The inverse transpose is the adjugate over the determinant, transposed.
    let out = [0, 1, 2].map(|r| (0..3).map(|c| adjugate[c][r] * n[c]).sum::<f32>() / det);
    let len = out.iter().map(|c| c * c).sum::<f32>().sqrt();
    if len == 0.0 || !len.is_finite() {
        return Err("a node transform that turns a normal into nothing".into());
    }
    Ok(out.map(|c| c / len))
}

fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: [f32; 3], b: [f32; 3]) {
        for k in 0..3 {
            assert!((a[k] - b[k]).abs() < 1e-5, "{a:?} != {b:?}");
        }
    }

    #[test]
    fn a_translation_and_rotation_matrix_moves_points_and_keeps_normals() {
        let m = matrix(Transform::Decomposed {
            translation: [1.0, 2.0, 3.0],
            // A quarter turn about +Y: the quaternion x y z w is (0, sin 45, 0, cos 45).
            rotation: [0.0, 0.70710677, 0.0, 0.70710677],
            scale: [1.0; 3],
        });
        close(point(&m, [1.0, 0.0, 0.0]), [1.0, 2.0, 2.0]);
        close(normal(&m, [1.0, 0.0, 0.0]).unwrap(), [0.0, 0.0, -1.0]);
    }

    #[test]
    fn a_scaling_squeezes_normals_the_other_way() {
        // Twice as long in x: a 45 degree normal leans to 63.4 degrees from x.
        let m = matrix(Transform::Decomposed {
            translation: [0.0; 3],
            rotation: [0.0, 0.0, 0.0, 1.0],
            scale: [2.0, 1.0, 1.0],
        });
        let n = normal(&m, [1.0, 1.0, 0.0]).unwrap();
        close(n, [0.4472136, 0.8944272, 0.0]);
        assert!(determinant(&m) > 0.0);
    }

    #[test]
    fn a_mirror_is_seen_by_its_determinant_and_a_flattening_transform_refused() {
        let mirror = matrix(Transform::Decomposed {
            translation: [0.0; 3],
            rotation: [0.0, 0.0, 0.0, 1.0],
            scale: [-1.0, 1.0, 1.0],
        });
        assert!(determinant(&mirror) < 0.0);
        close(normal(&mirror, [1.0, 0.0, 0.0]).unwrap(), [-1.0, 0.0, 0.0]);
        let flat = matrix(Transform::Decomposed {
            translation: [0.0; 3],
            rotation: [0.0, 0.0, 0.0, 1.0],
            scale: [1.0, 0.0, 1.0],
        });
        assert!(normal(&flat, [0.0, 1.0, 0.0]).is_err());
    }

    #[test]
    fn a_parents_transform_comes_after_the_childs_own() {
        let moved = |t: [f32; 3]| {
            matrix(Transform::Decomposed {
                translation: t,
                rotation: [0.0, 0.0, 0.0, 1.0],
                scale: [1.0; 3],
            })
        };
        let parent = moved([1.0, 0.0, 0.0]);
        let child = moved([0.0, 2.0, 0.0]);
        let world = mul(&parent, &child);
        close(point(&world, [0.0, 0.0, 0.0]), [1.0, 2.0, 0.0]);
        close(point(&IDENTITY, [3.0, 4.0, 5.0]), [3.0, 4.0, 5.0]);
    }

    /// A GLB of one triangle on one root node moved by `translation`.
    fn one_triangle_glb(translation: [f32; 3]) -> Vec<u8> {
        let mut bin = Vec::new();
        for v in [[0.0f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]] {
            bin.extend(v.iter().flat_map(|c| c.to_le_bytes()));
        }
        for _ in 0..3 {
            bin.extend([0.0f32, 0.0, 1.0].iter().flat_map(|c| c.to_le_bytes()));
        }
        bin.extend([0u16, 1, 2, 0].iter().flat_map(|i| i.to_le_bytes()));
        let json = json!({
            "asset": {"version": "2.0"},
            "scene": 0,
            "scenes": [{"nodes": [0]}],
            "nodes": [{
                "mesh": 0,
                "translation": translation,
                "extras": {"feature": "F1"},
            }],
            "meshes": [{"primitives": [{
                "attributes": {"POSITION": 0, "NORMAL": 1},
                "indices": 2,
                "extras": {"face": "F1:face(1)"},
            }]}],
            "buffers": [{"byteLength": bin.len()}],
            "bufferViews": [
                {"buffer": 0, "byteOffset": 0, "byteLength": 36},
                {"buffer": 0, "byteOffset": 36, "byteLength": 36},
                {"buffer": 0, "byteOffset": 72, "byteLength": 6},
            ],
            "accessors": [
                {
                    "bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3",
                    "min": [0.0, 0.0, 0.0], "max": [1.0, 1.0, 0.0],
                },
                {"bufferView": 1, "componentType": 5126, "count": 3, "type": "VEC3"},
                {"bufferView": 2, "componentType": 5123, "count": 3, "type": "SCALAR"},
            ],
        });
        let mut json = serde_json::to_vec(&json).unwrap();
        while !json.len().is_multiple_of(4) {
            json.push(b' ');
        }
        let total = 12 + 8 + json.len() + 8 + bin.len();
        let mut glb = Vec::new();
        glb.extend(b"glTF");
        glb.extend(2u32.to_le_bytes());
        glb.extend((total as u32).to_le_bytes());
        glb.extend((json.len() as u32).to_le_bytes());
        glb.extend(b"JSON");
        glb.extend(&json);
        glb.extend((bin.len() as u32).to_le_bytes());
        glb.extend(b"BIN\0");
        glb.extend(&bin);
        glb
    }

    #[test]
    fn a_nodes_own_transform_moves_its_mesh() {
        let glb = read(&one_triangle_glb([10.0, 20.0, 30.0]), true).unwrap();
        let mesh = glb.nodes[0].groups[0].mesh.as_ref().unwrap();
        close(mesh.positions[0], [10.0, 20.0, 30.0]);
        close(mesh.positions[1], [11.0, 20.0, 30.0]);
        close(mesh.positions[2], [10.0, 21.0, 30.0]);
    }
}
