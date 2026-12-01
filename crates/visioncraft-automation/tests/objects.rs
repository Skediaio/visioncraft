//! Imported objects through the host: the object's file is read from beside the project when
//! it is opened or added, and handed to a picture; a file that is not there or is not a GLB is
//! reported by the picture instead of its stand-in being drawn in silence.

use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use visioncraft_automation::commands::execute;
use visioncraft_automation::{Access, Headless, LoadedModel, Pictures, RenderRequest, Rendered};
use visioncraft_core::Project;

type Asked = Rc<std::cell::RefCell<Vec<RenderRequest>>>;

/// Pictures that draw nothing and remember what they were asked for.
struct Recorder(Asked);

impl Pictures for Recorder {
    fn render(
        &mut self,
        _project: &Project,
        _models: &BTreeMap<String, LoadedModel>,
        request: &RenderRequest,
    ) -> Result<Rendered, String> {
        self.0.borrow_mut().push(request.clone());
        Ok(Rendered {
            png: Vec::new(),
            info: json!({"renderer": "test", "problems": []}),
        })
    }
}

/// A folder with a project (`p.visioncraft`) that imports `objects`: (name, file, on disk).
fn folder(name: &str, objects: &[(&str, &str, Option<&[u8]>)]) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("objects-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("objects")).unwrap();
    let objects: Vec<Value> = objects
        .iter()
        .enumerate()
        .map(|(i, (object_name, file, bytes))| {
            if let Some(bytes) = bytes {
                let path = dir.join(file);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, bytes).unwrap();
            }
            json!({"id": format!("uo{}", i + 1), "name": object_name, "file": file, "size_m": [1, 1, 1]})
        })
        .collect();
    std::fs::write(
        dir.join("p.visioncraft"),
        format!(r#"{{"format_version": 1, "objects": {}}}"#, json!(objects)),
    )
    .unwrap();
    dir
}

/// A host on the project in `dir`, as the command line has one (`visioncraft-cli render`: any
/// file, so an object's relative file starts from the project's folder), with its pictures
/// recorded.
fn host(dir: &Path) -> (Headless, Asked) {
    let mut h = Headless::new(Access::any());
    execute(
        &mut h,
        "file.open",
        &json!({"path": dir.join("p.visioncraft")}),
    )
    .unwrap();
    let asked: Asked = Rc::new(std::cell::RefCell::new(Vec::new()));
    h.pictures = Some(Box::new(Recorder(asked.clone())));
    (h, asked)
}

fn render(h: &mut Headless) -> Value {
    execute(h, "view.render", &json!({"width": 16, "height": 16})).unwrap()
}

fn problems(out: &Value) -> Vec<String> {
    out["problems"]
        .as_array()
        .map(|p| {
            p.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// A GLB of `n` triangles side by side along x: a sheet `n` m long and 1 m deep, lying on the
/// ground, one primitive without a material.
fn sheet_glb(n: usize) -> Vec<u8> {
    let mut bin = Vec::new();
    let (mut lo, mut hi) = ([f32::MAX; 3], [f32::MIN; 3]);
    for i in 0..n {
        let x = i as f32;
        for v in [[x, 0.0, 0.0], [x + 1.0, 0.0, 0.0], [x, 1.0, 0.0]] {
            bin.extend(v.iter().flat_map(|f| f.to_le_bytes()));
            for k in 0..3 {
                lo[k] = lo[k].min(v[k]);
                hi[k] = hi[k].max(v[k]);
            }
        }
    }
    let doc = json!({
        "asset": {"version": "2.0"}, "scene": 0, "scenes": [{"nodes": [0]}],
        "nodes": [{"mesh": 0}],
        "meshes": [{"primitives": [{"attributes": {"POSITION": 0}}]}],
        "accessors": [{
            "bufferView": 0, "componentType": 5126, "count": 3 * n, "type": "VEC3",
            "min": lo, "max": hi,
        }],
        "bufferViews": [{"buffer": 0, "byteOffset": 0, "byteLength": bin.len()}],
        "buffers": [{"byteLength": bin.len()}],
    });
    let mut j = serde_json::to_vec(&doc).unwrap();
    while !j.len().is_multiple_of(4) {
        j.push(b' ');
    }
    let total = 12 + 8 + j.len() + 8 + bin.len();
    let mut out = Vec::with_capacity(total);
    out.extend(b"glTF");
    out.extend(2u32.to_le_bytes());
    out.extend((total as u32).to_le_bytes());
    out.extend((j.len() as u32).to_le_bytes());
    out.extend(b"JSON");
    out.extend(&j);
    out.extend((bin.len() as u32).to_le_bytes());
    out.extend(b"BIN\0");
    out.extend(&bin);
    out
}

/// The object files of the last picture asked for: (file, bytes).
fn files(asked: &Asked) -> Vec<(String, usize)> {
    asked
        .borrow()
        .last()
        .expect("a picture was asked for")
        .objects
        .iter()
        .map(|(file, bytes)| (file.clone(), bytes.len()))
        .collect()
}

#[test]
fn a_picture_is_given_the_files_of_the_projects_imported_objects() {
    let sheet = sheet_glb(3);
    let bench = sheet_glb(7);
    let dir = folder(
        "handed",
        &[
            ("Sheet", "objects/sheet.glb", Some(&sheet)),
            ("Bench", "objects/bench.glb", Some(&bench)),
        ],
    );
    let (mut h, asked) = host(&dir);
    let out = render(&mut h);
    assert!(problems(&out).is_empty(), "{out}");
    let got = asked.borrow()[0].objects.clone();
    assert_eq!(
        got.iter()
            .map(|(f, b)| (f.as_str(), b.len()))
            .collect::<Vec<_>>(),
        [
            ("objects/sheet.glb", sheet.len()),
            ("objects/bench.glb", bench.len())
        ],
        "the picture gets every object's file"
    );
    assert_eq!(&*got[0].1, &sheet[..]);
    assert_eq!(&*got[1].1, &bench[..]);
}

#[test]
fn a_project_without_imported_objects_hands_over_none() {
    let dir = folder("none", &[]);
    let (mut h, asked) = host(&dir);
    let out = render(&mut h);
    assert!(problems(&out).is_empty(), "{out}");
    assert!(files(&asked).is_empty());
}

#[test]
fn a_missing_object_file_is_reported_by_the_picture() {
    let sheet = sheet_glb(3);
    let dir = folder(
        "missing",
        &[
            ("Sheet", "objects/sheet.glb", Some(&sheet)),
            ("Bench", "objects/bench.glb", None),
        ],
    );
    let (mut h, asked) = host(&dir);
    let out = render(&mut h);
    assert_eq!(
        files(&asked),
        [("objects/sheet.glb".to_string(), sheet.len())],
        "the file that is there is handed over, the other is not"
    );
    let p = problems(&out);
    assert!(
        p.iter()
            .any(|p| p.contains("objects/bench.glb") && p.contains("Bench")),
        "the picture says which object it could not draw: {p:?}"
    );
    assert!(
        !p.iter().any(|p| p.contains("sheet.glb")),
        "the object that was handed over is not reported: {p:?}"
    );
}

#[test]
fn a_file_that_is_not_a_glb_is_reported_too() {
    let dir = folder(
        "notaglb",
        &[(
            "Sheet",
            "objects/sheet.glb",
            Some(b"not a glb at all".as_slice()),
        )],
    );
    let (mut h, asked) = host(&dir);
    let out = render(&mut h);
    assert!(files(&asked).is_empty(), "nothing is handed to the store");
    let p = problems(&out);
    assert!(
        p.iter()
            .any(|p| p.contains("objects/sheet.glb") && p.contains("GLB")),
        "{p:?}"
    );
}

#[test]
fn an_object_added_after_opening_is_read_and_an_undone_one_is_not_handed_over() {
    let sheet = sheet_glb(3);
    let dir = folder("added", &[]);
    std::fs::write(dir.join("objects/sheet.glb"), &sheet).unwrap();
    let (mut h, asked) = host(&dir);
    render(&mut h);
    assert!(files(&asked).is_empty());
    execute(
        &mut h,
        "object.add",
        &json!({"name": "Sheet", "file": "objects/sheet.glb", "size_m": [3, 1, 1]}),
    )
    .unwrap();
    let out = render(&mut h);
    assert!(problems(&out).is_empty(), "{out}");
    assert_eq!(
        files(&asked),
        [("objects/sheet.glb".to_string(), sheet.len())],
        "an object added since is read"
    );
    execute(&mut h, "edit.undo", &json!({})).unwrap();
    render(&mut h);
    assert!(
        files(&asked).is_empty(),
        "an undone object is not handed over"
    );
}

#[test]
fn a_file_over_the_limit_is_refused_by_its_size_and_not_read() {
    let dir = folder("toolarge", &[("Whale", "objects/whale.glb", None)]);
    // A sparse file one byte over the limit whose first bytes are a GLB's: were it read, it
    // would be handed over like any other.
    let mut f = std::fs::File::create(dir.join("objects/whale.glb")).unwrap();
    f.write_all(b"glTF").unwrap();
    let over = visioncraft_automation::MAX_OBJECT_BYTES as u64 + 1;
    f.set_len(over).unwrap();
    drop(f);
    assert_eq!(
        std::fs::metadata(dir.join("objects/whale.glb"))
            .unwrap()
            .len(),
        over
    );
    let (mut h, asked) = host(&dir);
    let out = render(&mut h);
    assert!(
        files(&asked).is_empty(),
        "an oversized file is not handed over: {:?}",
        files(&asked)
    );
    let why = h.state.object_missing.get("objects/whale.glb").unwrap();
    assert!(
        why.contains("objects/whale.glb") && why.contains("65 MB") && why.contains("64 MB"),
        "the reason names the file and the limit: {why}"
    );
    assert!(
        problems(&out)
            .iter()
            .any(|p| p.contains("objects/whale.glb") && p.contains("65 MB")),
        "{:?}",
        problems(&out)
    );
}

#[test]
fn another_project_does_not_get_the_last_ones_files() {
    let sheet = sheet_glb(3);
    let dir = folder(
        "two",
        &[
            ("Sheet", "objects/sheet.glb", Some(&sheet)),
            ("Bench", "objects/bench.glb", None),
        ],
    );
    let (mut h, asked) = host(&dir);
    let out = render(&mut h);
    assert_eq!(files(&asked).len(), 1);
    assert!(
        problems(&out).iter().any(|p| p.contains("bench.glb")),
        "{out}"
    );

    // A second project in another folder names the same files; there the sheet is missing and
    // the bench is not.
    let other = folder(
        "two-other",
        &[
            ("Sheet", "objects/sheet.glb", None),
            ("Bench", "objects/bench.glb", Some(&sheet)),
        ],
    );
    execute(
        &mut h,
        "file.open",
        &json!({"path": other.join("p.visioncraft")}),
    )
    .unwrap();
    asked.borrow_mut().clear();
    let out = render(&mut h);
    assert_eq!(
        files(&asked),
        [("objects/bench.glb".to_string(), sheet.len())],
        "the bytes of the project before are not this one's"
    );
    let p = problems(&out);
    assert!(
        p.iter().any(|p| p.contains("objects/sheet.glb")) && !p.iter().any(|p| p.contains("bench")),
        "{p:?}"
    );
}

#[test]
fn the_state_keeps_the_bytes_by_file_and_says_why_one_is_missing() {
    let sheet = sheet_glb(3);
    let dir = folder(
        "state",
        &[
            ("Sheet", "objects/sheet.glb", Some(&sheet)),
            ("Bench", "objects/bench.glb", None),
        ],
    );
    let (mut h, _) = host(&dir);
    let state = &h.state;
    assert_eq!(
        state.objects.keys().collect::<Vec<_>>(),
        ["objects/sheet.glb"],
        "held by the file the project names"
    );
    assert_eq!(&*state.objects["objects/sheet.glb"], &sheet[..]);
    let why = state.object_missing.get("objects/bench.glb").unwrap();
    assert!(
        why.contains("objects/bench.glb") && why.contains("cannot read"),
        "{why}"
    );
    execute(&mut h, "file.new", &json!({})).unwrap();
    assert!(h.state.objects.is_empty() && h.state.object_missing.is_empty());
}
