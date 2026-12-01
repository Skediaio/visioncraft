//! `tests/data/plate.3dcraft`: written by hand for this crate (format version 69, modelled on
//! 3dcraft's `crates/format/tests/fixtures/versions/v21.3dcraft`): sketch F1 on xy, a 40 x 20 mm
//! rectangle (lines e5..e8), extruded by F2 "Plate" by the variable `height` = 10 mm.
//!
//! `tests/data/plane-cut-house.3dcraft`: 3dcraft's own fixture of format version 78 (what 0.3.0
//! saves), copied unchanged from `crates/format/tests/fixtures/versions/v78.3dcraft` at tag
//! v0.3.0 (MIT, Johan Coppens): written by its `craft3d-cli`, never by hand. A block "House"
//! 40 x 30 x 20 mm is cut by three planes in one feature, "Roof" (`feature.planeCut`, the reason
//! for version 78): two slopes rising 8 over 15 from eaves at z = 12 mm to a ridge at y = 15 mm,
//! z = 20 mm, and the side x = 0 moved in by 2 mm. "Upper" is a kept copy of it, cut below
//! z = 6 mm. In closed form: Roof 38 x (30 x 12 + 30 x 8 / 2) = 18 240 mm3, Upper
//! 18 240 - 38 x 30 x 6 = 11 400 mm3.
//!
//! `tests/data/hydraulic-cylinder.3dcraft`, `flat-pack-bookcase.3dcraft` and `toggle-clamp.3dcraftasm`:
//! 3DCraft's published examples, copied unchanged from `docs/examples/published/` of
//! github.com/johancoppens/3dcraft at tag v0.3.0 (Johan Coppens; `ATTRIBUTION.md` has their
//! licences and sources). The first two are parts with colours a body inherits and faces with
//! colours of their own; the third is an assembly whose parts are placed by its mates.

use std::collections::{BTreeMap, BTreeSet};
use visioncraft_core::{ImportedModel, import_3dcraft, import_obj};

const PLATE: &[u8] = include_bytes!("data/plate.3dcraft");
const PLANE_CUT_HOUSE: &[u8] = include_bytes!("data/plane-cut-house.3dcraft");
const HYDRAULIC_CYLINDER: &[u8] = include_bytes!("data/hydraulic-cylinder.3dcraft");
const FLAT_PACK_BOOKCASE: &[u8] = include_bytes!("data/flat-pack-bookcase.3dcraft");
const TOGGLE_CLAMP: &[u8] = include_bytes!("data/toggle-clamp.3dcraftasm");
const VILLA: &[u8] = include_bytes!("../src/examples/villa.3dcraft");

fn bbox(model: &ImportedModel) -> ([f32; 3], [f32; 3]) {
    let mut lo = [f32::MAX; 3];
    let mut hi = [f32::MIN; 3];
    for p in &model.positions {
        for k in 0..3 {
            lo[k] = lo[k].min(p[k]);
            hi[k] = hi[k].max(p[k]);
        }
    }
    (lo, hi)
}

fn face_names(model: &ImportedModel) -> BTreeSet<String> {
    model
        .triangle_faces
        .iter()
        .map(|&f| model.faces[f as usize].name.clone())
        .collect()
}

fn expected_names() -> BTreeSet<String> {
    [
        "F2:side(e5)",
        "F2:side(e6)",
        "F2:side(e7)",
        "F2:side(e8)",
        "F2:startCap(e5,e6,e7,e8)",
        "F2:endCap(e5,e6,e7,e8)",
    ]
    .map(String::from)
    .into()
}

fn assert_close(got: [f32; 3], want: [f32; 3]) {
    for k in 0..3 {
        assert!((got[k] - want[k]).abs() < 1e-6, "{got:?} != {want:?}");
    }
}

#[test]
fn plate_imports_with_named_faces_in_metres() {
    let model = import_3dcraft(PLATE).unwrap();
    assert!(!model.triangles.is_empty());
    assert_eq!(model.triangle_faces.len(), model.triangles.len());
    assert!(
        model
            .triangle_faces
            .iter()
            .all(|&f| !model.faces[f as usize].name.is_empty())
    );
    assert_eq!(model.bodies.len(), 1);
    assert_eq!(
        (model.bodies[0].id.as_str(), model.bodies[0].name.as_str()),
        ("F2", "Plate")
    );
    assert!(model.faces.iter().all(|f| f.body == 0));
    let (lo, hi) = bbox(&model);
    // 3dcraft is Z up, the world Y up: (x, y, z) -> (x, z, -y), so the plate lies in XZ.
    assert_close(lo, [0.0, 0.0, -0.02]);
    assert_close(hi, [0.04, 0.01, 0.0]);
    assert!(model.normals.iter().all(|n| {
        let len = n.iter().map(|c| c * c).sum::<f32>();
        (len - 1.0).abs() < 1e-4
    }));
    assert_eq!(model.bodies[0].triangles, 0..model.triangles.len() as u32);
    assert!(model.warnings.is_empty());
    assert_eq!(face_names(&model), expected_names());
}

fn bodies(model: &ImportedModel) -> Vec<(String, String)> {
    model
        .bodies
        .iter()
        .map(|b| (b.id.clone(), b.name.clone()))
        .collect()
}

fn body_faces(model: &ImportedModel, body: u32) -> BTreeSet<String> {
    model
        .faces
        .iter()
        .filter(|f| f.body == body)
        .map(|f| f.name.clone())
        .collect()
}

/// The volume a body's triangles enclose, in m3, positive when they wind counter-clockwise seen
/// from outside (the promise of `ImportedModel::triangles`; the turn to Y up is a rotation).
fn volume(model: &ImportedModel, body: u32) -> f64 {
    let b = &model.bodies[body as usize];
    let p = |i: u32| model.positions[i as usize].map(f64::from);
    let range = b.triangles.start as usize..b.triangles.end as usize;
    model.triangles[range]
        .iter()
        .map(|t| {
            let (a, b, c) = (p(t[0]), p(t[1]), p(t[2]));
            (a[0] * (b[1] * c[2] - b[2] * c[1]) - a[1] * (b[0] * c[2] - b[2] * c[0])
                + a[2] * (b[0] * c[1] - b[1] * c[0]))
                / 6.0
        })
        .sum()
}

#[test]
fn a_format_78_design_opens() {
    // The 3dcraft crates at v0.1.3 refused it: "this file has format version 78, and this build
    // of 3DCraft reads up to version 69: a newer 3DCraft is needed to open it".
    let model = import_3dcraft(PLANE_CUT_HOUSE).unwrap();
    assert!(model.warnings.is_empty(), "{:?}", model.warnings);
    assert_eq!(
        bodies(&model),
        [("F3".into(), "Roof".into()), ("F4".into(), "Upper".into())]
    );
    assert_eq!(model.faces.len(), 14);
    // The faces the cuts left are named after their plane; the ones kept keep the name they had.
    let kept = [
        "F1:face(2)",
        "F1:face(3)",
        "F1:face(5)",
        "F3:cut(6)",
        "F3:cut(5)",
        "F3:cut(7)",
    ];
    assert_eq!(
        body_faces(&model, 0),
        [
            "F3:copy(0)/F1:face(0)",
            "F3:copy(0)/F1:face(2)",
            "F3:copy(0)/F1:face(3)",
            "F3:copy(0)/F1:face(5)",
            "F3:cut(6)",
            "F3:cut(5)",
            "F3:cut(7)",
        ]
        .map(String::from)
        .into()
    );
    let mut upper: BTreeSet<String> = kept.iter().map(|f| format!("F4:copy(0)/{f}")).collect();
    upper.insert("F4:cut(1)".into());
    assert_eq!(body_faces(&model, 1), upper);
    // 3dcraft is Z up; (x, y, z) -> (x, z, -y), in metres: x 2..40 mm, y 0..20 mm (z 0..20).
    assert_close(model.bodies[0].bounds[0], [0.002, 0.0, -0.03]);
    assert_close(model.bodies[0].bounds[1], [0.04, 0.02, 0.0]);
    assert_close(model.bodies[1].bounds[0], [0.002, 0.006, -0.03]);
    assert_close(model.bodies[1].bounds[1], [0.04, 0.02, 0.0]);
    // Each body: 7 faces, 10 vertices, 15 edges, so 2 x 15 - 2 x 7 = 16 triangles, and no point
    // is added inside a face.
    assert_eq!(model.bodies[0].triangles, 0..16);
    assert_eq!(model.bodies[1].triangles, 16..32);
    assert_eq!(model.triangle_faces.len(), 32);
    assert!(
        (volume(&model, 0) - 18.24e-6).abs() < 1e-9,
        "{}",
        volume(&model, 0)
    );
    assert!(
        (volume(&model, 1) - 11.4e-6).abs() < 1e-9,
        "{}",
        volume(&model, 1)
    );
}

#[test]
fn a_newer_format_is_refused_by_its_number() {
    // VisionCraft keeps no version of its own: the 3dcraft crates read up to theirs, and say so.
    assert_eq!(craft3d_format::FORMAT_VERSION, 78);
    let entries = craft3d_zipstore::read_stored(PLANE_CUT_HOUSE).unwrap();
    let manifest = entries
        .iter()
        .find(|e| e.name == "manifest.json")
        .unwrap()
        .data;
    let newer = String::from_utf8_lossy(manifest).replacen(
        "\"format_version\": 78",
        "\"format_version\": 79",
        1,
    );
    assert!(
        newer.contains("\"format_version\": 79"),
        "the manifest is pretty JSON"
    );
    let bytes = craft3d_zipstore::write_stored(&[("manifest.json", newer.as_bytes())]).unwrap();
    let err = import_3dcraft(&bytes).unwrap_err().to_string();
    assert!(
        err.contains("format version 79")
            && err.contains(&format!(
                "reads up to version {}",
                craft3d_format::FORMAT_VERSION
            )),
        "{err}"
    );
}

#[test]
fn face_names_survive_an_edit() {
    let mut doc = craft3d_format::from_bytes(PLATE).unwrap();
    doc.variables[0].expr = craft3d_doc::Expr::new("25 mm");
    let model = import_3dcraft(&craft3d_format::to_bytes(&doc).unwrap()).unwrap();
    let (_, hi) = bbox(&model);
    assert_close(hi, [0.04, 0.025, 0.0]);
    assert_eq!(face_names(&model), expected_names());
}

const CUBE: &str = "o Cube\nv 0 0 0\nv 1 0 0\nv 1 1 0\nv 0 1 0\nv 0 0 1\nv 1 0 1\nv 1 1 1\nv 0 1 1\n\
f 1 4 3 2\nf 5 6 7 8\nf 1 2 6 5\nf 2 3 7 6\nf 3 4 8 7\nf 4 1 5 8\n";

#[test]
fn obj_cube_without_normals_gets_flat_normals() {
    let m = import_obj(CUBE.as_bytes()).unwrap();
    assert_eq!(m.triangles.len(), 12); // six quads fanned
    assert_eq!(m.bodies.len(), 1);
    assert_eq!(
        (m.bodies[0].id.as_str(), m.faces[0].name.as_str()),
        ("Cube", "Cube")
    );
    assert_eq!(m.faces.len(), 1);
    assert_eq!(m.normals.len(), m.positions.len());
    // The first quad (1 4 3 2) lies at z = 0 and faces -Z.
    for &i in &m.triangles[0] {
        assert_close(m.normals[i as usize], [0.0, 0.0, -1.0]);
    }
    let (lo, hi) = bbox(&m);
    assert_close(lo, [0.0; 3]);
    assert_close(hi, [1.0; 3]);
}

#[test]
fn obj_with_normals_shares_vertices_and_splits_groups() {
    let obj = "v 0 0 0\nv 1 0 0\nv 0 1 0\nv 0 0 1\nvn 0 0 1\nvn 0 1 0\n\
g A\nf 1//1 2//1 3//1\ng B\nf -4//2 -3//2 -1//2\n";
    let m = import_obj(obj.as_bytes()).unwrap();
    assert_eq!(m.bodies.len(), 2);
    assert_eq!(
        m.faces.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(),
        ["A", "B"]
    );
    assert_eq!(m.triangle_faces, [0, 1]);
    assert_eq!(m.normals[m.triangles[0][0] as usize], [0.0, 0.0, 1.0]);
    assert_eq!(m.normals[m.triangles[1][0] as usize], [0.0, 1.0, 0.0]);
    assert_eq!(m.bodies[1].triangles, 1..2);
    assert!(import_obj(b"v 0 0 0\nf 1 2 3\n").is_err());
    assert!(import_obj(b"v 0 0 0\n").is_err());
}

#[test]
fn ship_propeller_imports_or_is_reported() {
    // Failed with a single fixed tolerance; the retry ladder must not lose the whole file.
    let bytes = include_bytes!("data/ship-propeller.3dcraft");
    let m = import_3dcraft(bytes).unwrap();
    eprintln!(
        "bodies {} triangles {} warnings {:?}",
        m.bodies.len(),
        m.triangles.len(),
        m.warnings
    );
    assert!(!m.bodies.is_empty() || !m.warnings.is_empty());
    assert_eq!(m.triangle_faces.len(), m.triangles.len());
}

// ---- colours per 3DCraft's rule, and assemblies, through its engine ----

/// A byte of an sRGB colour as linear light, as glTF's `baseColorFactor` and our colours are.
fn linear(byte: u8) -> f32 {
    let c = f32::from(byte) / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// Whether a material is the engine's default one (`plain`, linear).
fn is_default(c: [f32; 4], plain: [f32; 3]) -> bool {
    (0..3).all(|k| (c[k] - plain[k]).abs() < 1e-5)
}

/// The `extras` of a glTF object, as JSON.
fn extras(e: &gltf::json::Extras) -> serde_json::Value {
    e.as_ref()
        .and_then(|raw| serde_json::from_str(raw.get()).ok())
        .unwrap_or(serde_json::Value::Null)
}

type Colour = Option<[f32; 4]>;

/// What 3DCraft's own engine says of the colours of `bytes`, read here independently of the
/// import: its `file.export` to glTF (a primitive per face name) in a session in memory, at the
/// coarse tolerance the import asks for (the largest body's diagonal over 50: the mesh is thrown
/// away, only the colours matter). Per (feature id, face name) the colour of the primitive's
/// material, `None` for the engine's default material (a face without a colour); and per feature
/// id the body's colour by the import's rule: `None` where any of its primitives has the default
/// material, else the colour most of its face names share.
fn engine_colours(
    name: &str,
    bytes: &[u8],
) -> (BTreeMap<(String, String), Colour>, BTreeMap<String, Colour>) {
    let doc = craft3d_format::from_bytes(bytes).unwrap();
    let largest = craft3d_regen::regenerate(&doc)
        .bodies()
        .filter_map(|(_, b)| b.bbox().ok())
        .map(|b| b.diagonal())
        .fold(0.0, f64::max);
    let mut session = craft3d_engine::Session::new(craft3d_engine::Workspace::memory());
    session.open_bytes(name, bytes).unwrap();
    session
        .execute(
            "file.export",
            &serde_json::json!({"path": "colours.glb", "primitives": "faces", "tolerance": largest / 50.0}),
        )
        .unwrap();
    let glb = session.take_file("colours.glb").unwrap();
    let gltf = gltf::Gltf::from_slice(&glb).unwrap();
    let plain = craft3d_render::RenderParams::default().color.map(linear);
    let materials: Vec<Colour> = gltf
        .document
        .materials()
        .map(|m| {
            let c = m.pbr_metallic_roughness().base_color_factor();
            (!is_default(c, plain)).then_some(c)
        })
        .collect();
    let mut faces = BTreeMap::new();
    let mut bodies = BTreeMap::new();
    for node in gltf.document.nodes() {
        let feature = extras(node.extras())["feature"]
            .as_str()
            .unwrap()
            .to_string();
        let Some(mesh) = node.mesh() else {
            continue;
        };
        let mut groups: Vec<Colour> = Vec::new();
        for p in mesh.primitives() {
            let face = extras(p.extras())["face"].as_str().unwrap().to_string();
            let c = p
                .material()
                .index()
                .and_then(|i| materials.get(i))
                .copied()
                .flatten();
            faces.entry((feature.clone(), face)).or_insert(c);
            groups.push(c);
        }
        let body = if groups.contains(&None) {
            None
        } else {
            // The colour most primitives share; the first met among equals.
            let count = |c: [f32; 4]| groups.iter().filter(|g| **g == Some(c)).count();
            let mut best: Option<([f32; 4], usize)> = None;
            for c in groups.iter().flatten() {
                let n = count(*c);
                if best.is_none_or(|(_, m)| n > m) {
                    best = Some((*c, n));
                }
            }
            best.map(|(c, _)| c)
        };
        bodies.insert(feature, body);
    }
    (faces, bodies)
}

/// The colour of the feature that made each body, as the import gave it before the engine's rule
/// (a fixed or evaluable body colour; one that does not evaluate is left unset).
fn own_colours(bytes: &[u8]) -> BTreeMap<String, Colour> {
    let doc = craft3d_format::from_bytes(bytes).unwrap();
    doc.features
        .iter()
        .map(|f| {
            let own = doc
                .body_properties(f.id)
                .and_then(|p| p.appearance.as_ref())
                .and_then(|a| a.resolve(None).ok())
                .map(|a| {
                    let [r, g, b] = a.color.map(linear);
                    [r, g, b, 1.0]
                });
            (f.id.to_string(), own)
        })
        .collect()
}

/// Two colours as good as the same: the engine's come out of its own pow in 64 bits, ours of
/// `linear` in 32, so the seventh digit may differ.
fn same(a: Colour, b: Colour) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => (0..4).all(|k| (a[k] - b[k]).abs() < 1e-5),
        _ => false,
    }
}

/// Every face of the imported model has the colour the engine gives it (its own, else its
/// body's), and at least one face has a colour other than the one the feature that made its
/// body gives: a colour inherited from the body it was made from, or a face's own.
fn assert_colours_follow_the_engine(name: &str, bytes: &[u8]) {
    let model = import_3dcraft(bytes).unwrap();
    let (engine_faces, engine_bodies) = engine_colours(name, bytes);
    let own = own_colours(bytes);
    let colour_of = |f: &visioncraft_core::Face| f.color.or(model.bodies[f.body as usize].color);
    let (mut compared, mut other_than_own) = (0, 0);
    let mut differing = Vec::new();
    for f in &model.faces {
        let body = &model.bodies[f.body as usize];
        let Some(engine) = engine_faces.get(&(body.id.clone(), f.name.clone())) else {
            continue;
        };
        compared += 1;
        let engine = engine.or(engine_bodies[&body.id]);
        if !same(colour_of(f), engine) {
            differing.push((
                format!("{} of {} {}", f.name, body.id, body.name),
                colour_of(f),
                engine,
            ));
        }
        if !same(colour_of(f), own[&body.id]) {
            other_than_own += 1;
        }
    }
    eprintln!(
        "{name}: {compared} faces compared with the engine, {} differ, {other_than_own} coloured other than by their own feature",
        differing.len()
    );
    assert!(compared > 10, "the engine's export names hardly any face");
    assert!(
        differing.is_empty(),
        "{} of {compared} faces have another colour than the engine gives, e.g. {:#?}",
        differing.len(),
        &differing[..differing.len().min(3)]
    );
    assert!(
        other_than_own > 0,
        "no face has a colour but its own feature's: inheritance and face colours are not read"
    );
}

#[test]
fn hydraulic_cylinder_is_coloured_as_3dcraft_colours_it() {
    assert_colours_follow_the_engine("hydraulic-cylinder.3dcraft", HYDRAULIC_CYLINDER);
}

#[test]
fn flat_pack_bookcase_is_coloured_as_3dcraft_colours_it() {
    assert_colours_follow_the_engine("flat-pack-bookcase.3dcraft", FLAT_PACK_BOOKCASE);
}

#[test]
fn the_villa_meshes_as_before() {
    // origin/main gives 63,710 triangles for the villa at our per-body tolerance (a thousandth of
    // each body's diagonal); the engine's one tolerance for the whole model would give 16,906.
    // The colours come from the engine now, the mesh still from us.
    let model = import_3dcraft(VILLA).unwrap();
    assert_eq!(model.triangles.len(), 63_710);
    assert_eq!(model.triangle_faces.len(), model.triangles.len());
}

#[test]
fn an_assembly_imports_with_its_parts_placed() {
    let model = import_3dcraft(TOGGLE_CLAMP).unwrap();
    eprintln!(
        "toggle clamp: bodies {} faces {} triangles {} warnings {:?}",
        model.bodies.len(),
        model.faces.len(),
        model.triangles.len(),
        model.warnings
    );
    assert!(model.bodies.len() > 1, "{} bodies", model.bodies.len());
    assert_eq!(model.triangle_faces.len(), model.triangles.len());
    assert!(model.faces.iter().all(|f| !f.name.is_empty()));
    let names: std::collections::HashSet<&str> =
        model.faces.iter().map(|f| f.name.as_str()).collect();
    eprintln!(
        "toggle clamp: {} faces, {} distinct names",
        model.faces.len(),
        names.len()
    );
    assert_eq!(names.len(), model.faces.len(), "all face names unique");
    // The parts are placed by the assembly's mates: they do not all sit at the same place.
    let first = model.bodies[0].bounds;
    assert!(
        model.bodies.iter().skip(1).any(|b| b.bounds != first),
        "every body has the bounds {first:?}"
    );
    // Metres and Y up, as the engine writes glTF: a bench clamp of about 20 cm over all.
    let (lo, hi) = bbox(&model);
    let size = [hi[0] - lo[0], hi[1] - lo[1], hi[2] - lo[2]];
    assert!(size.iter().all(|s| *s > 0.01 && *s < 2.0), "{size:?}");
    assert!(model.normals.iter().all(|n| {
        let len = n.iter().map(|c| c * c).sum::<f32>();
        (len - 1.0).abs() < 1e-3
    }));
}

#[test]
fn the_codec_keeps_the_colours_of_faces() {
    let m = import_3dcraft(HYDRAULIC_CYLINDER).unwrap();
    assert!(m.faces.iter().any(|f| f.color.is_some()));
    assert_eq!(ImportedModel::from_bytes(&m.to_bytes()).unwrap(), m);
    let a = import_3dcraft(TOGGLE_CLAMP).unwrap();
    assert_eq!(ImportedModel::from_bytes(&a.to_bytes()).unwrap(), a);
}
