//! Reads a library GLB (self-contained glTF 2.0, metres, Y up) into plain CPU data: one merged
//! triangle list per material with the node transforms applied, the materials with the roles of
//! their images, and the still-encoded images. Decoding the images and everything on the GPU is
//! somebody else's job (`assets`, `library`).
//!
//! A model with animations (glTF 2.0, "Animations") keeps the nodes they move as rigid parts
//! ([`Glb::parts`]) and its clips ([`Glb::clips`]). A channel that is malformed, or that moves
//! nothing here, is left out with a warning ([`Glb::animation_warnings`]): the model still
//! loads, as a file without that animation would. Only broken geometry refuses a file.
//! [`Glb::rest_prims`] draws such a model whole at its rest pose.
//!
//! A model with a skin (glTF 2.0, "Skins") keeps its skinned meshes in bind space
//! ([`Glb::skins`]): their joints are nodes of the rig, moved by the clips, and the scene poses
//! the vertices on the GPU by a joint palette per frame (`visioncraft_core::keyframes::palette`).

use glam::{Mat3, Mat4, Vec3};
use gltf::accessor::{DataType, Dimensions};
use gltf::animation::Property;
use gltf::scene::Transform;
use std::collections::{HashMap, HashSet};
use visioncraft_core::keyframes::{self, Channel, Clip, Interpolation, Matrix, Path, Trs};
use visioncraft_core::playback;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Alpha {
    Opaque,
    Mask(f32),
    Blend,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GlbMaterial {
    pub name: String,
    /// Linear RGBA.
    pub base_color: [f32; 4],
    pub metallic: f32,
    pub roughness: f32,
    /// Indices into [`Glb::images`].
    pub base_image: Option<usize>,
    pub normal_image: Option<usize>,
    /// `metallicRoughnessTexture`'s image (G = roughness, B = metallic).
    pub orm_image: Option<usize>,
    /// The red channel of `orm_image` is ambient occlusion: the file's `occlusionTexture` is
    /// that image (a packed ORM, as TextureCraft writes one). glTF leaves the red channel of a
    /// `metallicRoughnessTexture` undefined, so without such a texture it is not read.
    pub orm_ao: bool,
    /// `occlusionTexture`'s image when it is another image than `orm_image` (the renderer's own
    /// occlusion slot reads it). `None` without an `occlusionTexture`, or when it is `orm_image`.
    pub occlusion_image: Option<usize>,
    /// `occlusionTexture.strength` (1 when absent): `ao = 1 + strength * (texel.r - 1)`.
    pub occlusion_strength: f32,
    /// `normalTexture.scale` (1 when absent): the tangent-space normal's x and y are scaled by it.
    pub normal_scale: f32,
    pub emissive: [f32; 3],
    /// `KHR_materials_emissive_strength` (1 when absent).
    pub emissive_strength: f32,
    pub alpha: Alpha,
    pub double_sided: bool,
    /// Named like glass or using `KHR_materials_transmission`.
    pub glass: bool,
    /// A light fixture's emitting part: its name ends in `_emitter`.
    pub emitter: bool,
}

impl Default for GlbMaterial {
    fn default() -> Self {
        Self {
            name: String::new(),
            base_color: [0.8, 0.8, 0.8, 1.0],
            metallic: 0.0,
            roughness: 0.7,
            base_image: None,
            normal_image: None,
            orm_image: None,
            orm_ao: false,
            occlusion_image: None,
            occlusion_strength: 1.0,
            normal_scale: 1.0,
            emissive: [0.0; 3],
            emissive_strength: 1.0,
            alpha: Alpha::Opaque,
            double_sided: false,
            glass: false,
            emitter: false,
        }
    }
}

/// All triangles of one material.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Prim {
    pub material: usize,
    pub positions: Vec<[f32; 3]>,
    pub normals: Vec<[f32; 3]>,
    pub uvs: Vec<[f32; 2]>,
    pub indices: Vec<u32>,
}

/// A node an animation moves, kept whole with the nodes under it that no animation moves on
/// their own. Until a clip plays, [`Glb::rest_prims`] draws it where the file has it.
#[derive(Clone, Debug, PartialEq)]
pub struct AnimatedPart {
    /// The part's node in the file: where to find it, and what matches it to a part of the
    /// first level when it has no name ([`match_level`]).
    pub node: usize,
    /// The node's name in the file (empty without one): what a level of detail's file knows
    /// the same part by ([`part_key`]), and what a warning calls it by.
    pub name: String,
    /// Its triangles in the node's own space: the node's own transform is not applied.
    pub prims: Vec<Prim>,
    /// The node's transform in the file.
    pub rest: Trs,
    /// The part it hangs under (`None`: the model's root). Parts are in the order of their
    /// nodes in the file, so a parent may have a higher index than its child: nothing may
    /// assume parents come first.
    pub parent: Option<usize>,
}

/// The most joints a skin may have: what the renderer's palette holds
/// (`visioncraft_render::MAX_JOINTS`).
const MAX_JOINTS: usize = 256;

/// A primitive of a skinned mesh (glTF 2.0, "Skins"): a primitive with `JOINTS_0` and
/// `WEIGHTS_0` on a node that has a skin. Its triangles are in bind space, as the file has
/// them: the node's own transform is not applied (glTF ignores it for a skinned mesh; the scene
/// draws them through the node's transform and poses them on the GPU by a joint palette).
#[derive(Clone, Debug, PartialEq)]
pub struct SkinnedPrim {
    pub material: usize,
    pub positions: Vec<[f32; 3]>,
    pub normals: Vec<[f32; 3]>,
    pub uvs: Vec<[f32; 2]>,
    pub indices: Vec<u32>,
    /// Per vertex: the joints that move it, indices into [`Skin::joints`].
    pub joints: Vec<[u16; 4]>,
    /// Per vertex: their weights, 0 or more, summing to about 1 (normalised on upload). A
    /// vertex with more than four influences in the file keeps the four largest, renormalised.
    pub weights: Vec<[f32; 4]>,
}

/// The skinned meshes under one node: where the node has them, and their primitives.
#[derive(Clone, Debug, PartialEq)]
pub struct SkinnedMesh {
    /// The node the skinned mesh hangs under, and its name (empty without one).
    pub node: usize,
    pub name: String,
    /// The node's transform in model space in the file (at rest): what its vertices are drawn
    /// through, as the instance matrix. The node's own transform moves nothing of a skinned
    /// mesh (glTF): the joint palettes are in this space too ([`Self::space_inverse`]), so the
    /// two cancel and the joints alone place the vertices.
    pub space: Matrix,
    /// [`Self::space`] inverted: what every palette starts from.
    pub space_inverse: Matrix,
    pub prims: Vec<SkinnedPrim>,
}

/// A skin (glTF 2.0, "Skins"): the joints its meshes are bound to, and how.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Skin {
    /// Its name in the file (empty without one): what a warning calls it by.
    pub name: String,
    /// The joints by their index among [`Glb::parts`] (the rig): the nodes the clips move.
    pub joints: Vec<usize>,
    /// Per joint, its inverse bind matrix (column-major): a vertex of bind space into the
    /// joint's space at the bind pose. The identity without `inverseBindMatrices`, as the
    /// specification says.
    pub inverse_bind: Vec<Matrix>,
    /// The most influences (a weight above 0) a vertex has in the file. More than four are cut
    /// to the four largest, renormalised, and said in [`Glb::animation_warnings`].
    pub influences_max: usize,
    /// The skinned meshes bound to it.
    pub meshes: Vec<SkinnedMesh>,
}

/// The key a level of detail's moving part is matched by: its node's name without a trailing
/// `_LOD<n>` (`n` digits only; case-sensitive), `None` for a node without a name. `door_LOD2`
/// and `door` are both `door`; `door_LODx`, `door_LOD` and `door_lod1` stay whole.
pub fn part_key(name: &str) -> Option<&str> {
    if name.is_empty() {
        return None;
    }
    Some(match name.rsplit_once("_LOD") {
        Some((key, n)) if !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()) => key,
        _ => name,
    })
}

/// Which moving parts of a level of detail are which of the first level's: the one rule the
/// window poses by ([`crate::scene`]) and `query.clips` warns by
/// ([`crate::model_animation`]), so that the two cannot disagree.
///
/// A part is matched **by name**: its key ([`part_key`]) is looked up among the first level's
/// parts. Only where no name decides does the node's **index** in the file match, as it always
/// did: a node without a name on either side, or a name that appears twice in a level (which
/// [`Self::twice`] says). A part of the first level that a name claimed is never matched by
/// index as well.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LevelMatch {
    /// Per part of the level, the first level's part it is (`None`: one of its own, drawn at
    /// rest).
    pub of_level: Vec<Option<usize>>,
    /// Per part of the first level, the level's part that draws it (`None`: not drawn at this
    /// level).
    pub of_first: Vec<Option<usize>>,
    /// Each name that appears more than once in a level and in the other level too, so that
    /// its parts were matched by index: the name, how many times in the level, and in the
    /// first level.
    pub twice: Vec<(String, usize, usize)>,
}

/// Which parts of `level` are which of `first` ([`LevelMatch`]): per part its glTF node and
/// name, as [`Glb::nodes`] has them.
pub fn match_level(first: &[(usize, String)], level: &[(usize, String)]) -> LevelMatch {
    fn keys(nodes: &[(usize, String)]) -> Vec<Option<&str>> {
        nodes.iter().map(|(_, name)| part_key(name)).collect()
    }
    fn count(keys: &[Option<&str>], key: &str) -> usize {
        keys.iter().filter(|k| **k == Some(key)).count()
    }
    let (first_keys, level_keys) = (keys(first), keys(level));
    let mut m = LevelMatch {
        of_level: vec![None; level.len()],
        of_first: vec![None; first.len()],
        twice: Vec::new(),
    };
    // By name: a key that appears once in each level.
    for (li, key) in level_keys.iter().enumerate() {
        let Some(k) = *key else {
            continue;
        };
        if count(&level_keys, k) > 1 || count(&first_keys, k) > 1 {
            continue;
        }
        if let Some(fj) = first_keys.iter().position(|x| *x == Some(k)) {
            m.of_level[li] = Some(fj);
            m.of_first[fj] = Some(li);
        }
    }
    // By index, where no name decides: a node without a name on either side, or a name that
    // appears twice in a level (then the same name on both sides). A part of the first level
    // that a name claimed is left to it.
    for (li, (node, _)) in level.iter().enumerate() {
        if m.of_level[li].is_some() {
            continue;
        }
        let Some(fj) = first.iter().position(|(n, _)| n == node) else {
            continue;
        };
        if m.of_first[fj].is_some() {
            continue;
        }
        let twice = match (level_keys[li], first_keys[fj]) {
            (Some(a), Some(b)) => {
                a == b && (count(&level_keys, a) > 1 || count(&first_keys, b) > 1)
            }
            _ => false,
        };
        if level_keys[li].is_none() || first_keys[fj].is_none() || twice {
            m.of_level[li] = Some(fj);
            m.of_first[fj] = Some(li);
        }
    }
    // The names that made a match ambiguous: more than once in a level, and in the other level
    // too.
    for key in level_keys.iter().chain(&first_keys).flatten() {
        let (in_level, in_first) = (count(&level_keys, key), count(&first_keys, key));
        let ambiguous = (in_level > 1 && in_first > 0) || (in_first > 1 && in_level > 0);
        if ambiguous && !m.twice.iter().any(|(k, _, _)| k == key) {
            m.twice.push((key.to_string(), in_level, in_first));
        }
    }
    m
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Glb {
    /// The triangles of the nodes no animation moves, in model space.
    pub prims: Vec<Prim>,
    pub materials: Vec<GlbMaterial>,
    /// Encoded (JPEG or PNG) bytes per glTF image.
    pub images: Vec<Vec<u8>>,
    /// The nodes the animations move, by their index in the file: every node a channel targets,
    /// with the nodes between it and the root (a fixed node there is part of its chain). Empty
    /// without animations.
    pub parts: Vec<AnimatedPart>,
    /// The animations, their channels targeting `parts`. Empty without animations, and
    /// without an animation nothing of which can play (see `animation_warnings`).
    pub clips: Vec<Clip>,
    /// What was left out of the animations and why: a malformed channel, an animation that
    /// moves nothing here; a skin with more than four influences a vertex (cut to the four
    /// largest), a primitive on a skinned node without skin attributes (bound to its first
    /// joint, as glTF defaults it). Empty for most files.
    pub animation_warnings: Vec<String>,
    /// The skins a node with a mesh uses, by their index in the file (the others are empty).
    /// Empty without skins.
    pub skins: Vec<Skin>,
}

impl Glb {
    /// The bones the clips move, for playback and queries: each part's rest transform and
    /// parent part, with the clips. `None` for a model that stands still.
    pub fn rig(&self) -> Option<keyframes::Rig> {
        if self.parts.is_empty() {
            return None;
        }
        Some(keyframes::Rig {
            rest: self.parts.iter().map(|p| p.rest).collect(),
            parents: self.parts.iter().map(|p| p.parent).collect(),
            clips: self.clips.clone(),
        })
    }

    /// The clips, what was left out of them, the bones they move ([`Self::rig`]) and the glTF
    /// node of each, the skin, and where the model's lowest point is at rest (what an imported
    /// object is raised by).
    pub fn animation(&self) -> playback::Animation {
        let rest = self.rest_prims();
        playback::Animation {
            clips: self.clips.clone(),
            warnings: self.animation_warnings.clone(),
            rig: self.rig(),
            rest_low_y: playback::lowest_y(
                rest.iter().flat_map(|p| p.positions.iter()).map(|q| q[1]),
            ),
            nodes: self.nodes(),
            // The first skin with a mesh: what `query.clips` tells of.
            skin: self
                .skins
                .iter()
                .find(|s| !s.meshes.is_empty())
                .map(|s| playback::SkinInfo {
                    joints: s.joints.len(),
                    influences_max: s.influences_max,
                }),
        }
    }

    /// The node of each bone of the rig, as [`Self::parts`] have it: the glTF node's index in
    /// the file and its name. What the parts of a level of detail are matched to the first
    /// level's by ([`match_level`]), for the pose and for `query.clips`' warnings, and what a
    /// joint is called in `query.part_pose`.
    pub fn nodes(&self) -> Vec<(usize, String)> {
        self.parts
            .iter()
            .map(|p| (p.node, p.name.clone()))
            .collect()
    }
}

impl Glb {
    /// The whole model at its rest pose: `prims` with every part where the file has it. For
    /// what a model measures and its thumbnail; the scene draws `prims` and the parts apart,
    /// so that a clip can move them.
    /// Nothing moves in most models: then these are `prims` themselves, not a copy.
    pub fn rest_prims(&self) -> std::borrow::Cow<'_, [Prim]> {
        if self.parts.is_empty() && self.skins.is_empty() {
            return std::borrow::Cow::Borrowed(&self.prims);
        }
        let mut out = self.prims.clone();
        let parents: Vec<Option<usize>> = self.parts.iter().map(|p| p.parent).collect();
        let rest: Vec<Trs> = self.parts.iter().map(|p| p.rest).collect();
        for (part, m) in self
            .parts
            .iter()
            .zip(keyframes::model_space(&parents, &rest))
        {
            let xf = Mat4::from_cols_array(&m);
            for prim in &part.prims {
                merge(
                    &mut out,
                    prim.material,
                    &prim.positions,
                    &prim.normals,
                    &prim.uvs,
                    &prim.indices,
                    xf,
                );
            }
        }
        // A skinned mesh at rest lies in bind space under its node, where the file has it. Its
        // triangles are wound for the node's transform (turned where the node mirrors), and
        // `merge` turns them for it again: so back to the file's winding first.
        for (prim, space) in self
            .skins
            .iter()
            .flat_map(|s| &s.meshes)
            .flat_map(|m| m.prims.iter().map(move |p| (p, &m.space)))
        {
            let indices = if Mat4::from_cols_array(space).determinant() < 0.0 {
                turned(&prim.indices)
            } else {
                prim.indices.clone()
            };
            merge(
                &mut out,
                prim.material,
                &prim.positions,
                &prim.normals,
                &prim.uvs,
                &indices,
                Mat4::from_cols_array(space),
            );
        }
        std::borrow::Cow::Owned(out)
    }
}

/// The triangles of `indices` with their winding turned (every second and third corner
/// swapped): what a transform that mirrors does to them.
fn turned(indices: &[u32]) -> Vec<u32> {
    indices
        .as_chunks::<3>()
        .0
        .iter()
        .flat_map(|t| [t[0], t[2], t[1]])
        .collect()
}

fn smooth_normals(positions: &[[f32; 3]], indices: &[u32]) -> Vec<[f32; 3]> {
    let mut n = vec![Vec3::ZERO; positions.len()];
    for t in indices.as_chunks::<3>().0 {
        let p = |i: u32| Vec3::from(positions[i as usize]);
        let f = (p(t[1]) - p(t[0])).cross(p(t[2]) - p(t[0]));
        for &i in t.iter() {
            n[i as usize] += f;
        }
    }
    n.into_iter()
        .map(|v| v.normalize_or(Vec3::Y).to_array())
        .collect()
}

/// A primitive's triangles into the `Prim` of their material: positions through `xf`, normals
/// through the inverse transpose, the winding turned where `xf` mirrors.
fn merge(
    prims: &mut Vec<Prim>,
    material: usize,
    positions: &[[f32; 3]],
    normals: &[[f32; 3]],
    uvs: &[[f32; 2]],
    indices: &[u32],
    xf: Mat4,
) {
    let at = match prims.iter().position(|q| q.material == material) {
        Some(i) => i,
        None => {
            prims.push(Prim {
                material,
                ..Default::default()
            });
            prims.len() - 1
        }
    };
    let normal_xf = Mat3::from_mat4(xf).inverse().transpose();
    let flip = xf.determinant() < 0.0;
    let dst = &mut prims[at];
    let base = dst.positions.len() as u32;
    dst.positions.extend(
        positions
            .iter()
            .map(|&q| xf.transform_point3(Vec3::from(q)).to_array()),
    );
    dst.normals.extend(
        normals
            .iter()
            .map(|&n| (normal_xf * Vec3::from(n)).normalize_or(Vec3::Y).to_array()),
    );
    dst.uvs.extend(uvs);
    if flip {
        for t in indices.as_chunks::<3>().0 {
            dst.indices.extend([t[0], t[2], t[1]].map(|i| i + base));
        }
    } else {
        dst.indices.extend(indices.iter().map(|i| i + base));
    }
}

/// The parent of every node the scene reaches (the first one it is found under, as the walk
/// draws it) and how many times each is reached. A hierarchy that loops back on itself is
/// refused: the walk below would never end in it.
fn tree_of(
    doc: &gltf::Document,
    scene: gltf::Scene,
) -> Result<(Vec<Option<usize>>, Vec<u8>), String> {
    let n = doc.nodes().count();
    let (mut parent, mut reached, mut state) = (vec![None; n], vec![0u8; n], vec![0u8; n]);
    // `state`: 0 unseen, 1 on the path being walked, 2 left behind.
    let mut stack: Vec<(gltf::Node, bool)> = Vec::new();
    for root in scene.nodes() {
        reached[root.index()] = reached[root.index()].saturating_add(1);
        stack.push((root, false));
    }
    while let Some((node, leaving)) = stack.pop() {
        let i = node.index();
        if leaving {
            state[i] = 2;
            continue;
        }
        if state[i] == 1 {
            return Err("the node hierarchy loops".into());
        }
        if state[i] == 2 {
            continue;
        }
        state[i] = 1;
        stack.push((node.clone(), true));
        for child in node.children() {
            let c = child.index();
            reached[c] = reached[c].saturating_add(1);
            if parent[c].is_none() {
                parent[c] = Some(i);
            }
            stack.push((child, false));
        }
    }
    Ok((parent, reached))
}

/// The nodes the animations keep apart, by index: every node a channel moves, with the nodes
/// between it and the root, so that a fixed node there (a chest under a lid) is not lost. A
/// node no channel moves whose own transform is the identity adds nothing to that chain and
/// stays in the static model.
fn kept_nodes(doc: &gltf::Document, tree: &[Option<usize>], moved: &HashSet<usize>) -> Vec<usize> {
    let mut kept = moved.clone();
    let mut under: Vec<usize> = kept.iter().copied().collect();
    while let Some(n) = under.pop() {
        if let Some(p) = tree[n]
            && kept.insert(p)
        {
            under.push(p);
        }
    }
    let identity = |n: usize| {
        doc.nodes().nth(n).is_some_and(|node| {
            let (t, r, s) = node.transform().decomposed();
            t == [0.0; 3] && r == [0.0, 0.0, 0.0, 1.0] && s == [1.0; 3]
        })
    };
    kept.retain(|n| moved.contains(n) || !identity(*n));
    let mut kept: Vec<usize> = kept.into_iter().collect();
    kept.sort_unstable();
    kept
}

/// The floats of an animation accessor with `dims` components per element, or a message. The
/// crate's reader trusts the file where glTF does not: an empty accessor, a view too small, a
/// stride under the element all end badly there, so they are refused here first. A rotation may
/// be stored as normalised 8- or 16-bit integers (`quantised`).
fn floats<'a, 's, F>(
    accessor: gltf::Accessor<'a>,
    dims: Dimensions,
    quantised: bool,
    data: F,
) -> Result<Vec<f32>, String>
where
    F: Clone + Fn(gltf::Buffer<'a>) -> Option<&'s [u8]>,
{
    if accessor.sparse().is_some() {
        return Err("sparse, which an animation does not use here".into());
    }
    let Some(view) = accessor.view() else {
        return Err("in no buffer view".into());
    };
    if data(view.buffer()).is_none() {
        return Err("in a buffer that is not embedded".into());
    }
    let (count, item) = (accessor.count(), accessor.size());
    if count == 0 {
        return Err("empty".into());
    }
    let stride = view.stride().unwrap_or(item);
    if stride < item {
        return Err(format!("packed with a byteStride of {stride} under {item}"));
    }
    let need = accessor.offset() as u64 + stride as u64 * (count as u64 - 1) + item as u64;
    if need > view.length() as u64 {
        return Err("beyond their buffer view".into());
    }
    if accessor.dimensions() != dims {
        return Err(format!("{:?}, not {dims:?}", accessor.dimensions()));
    }
    let mut out = Vec::with_capacity(count * dims.multiplicity());
    macro_rules! read {
        (scalar $t:ty) => {{
            for v in gltf::accessor::Iter::<$t>::new(accessor, data.clone())
                .ok_or("beyond their buffer view")?
            {
                out.push(v as f32);
            }
        }};
        ($t:ty) => {{
            for v in gltf::accessor::Iter::<$t>::new(accessor, data.clone())
                .ok_or("beyond their buffer view")?
            {
                out.extend(v.map(|c| c as f32));
            }
        }};
    }
    match accessor.data_type() {
        DataType::F32 => match dims {
            Dimensions::Scalar => read!(scalar f32),
            Dimensions::Vec3 => read!([f32; 3]),
            _ => read!([f32; 4]),
        },
        DataType::I8 if quantised => {
            read!([i8; 4]);
            for v in &mut out {
                *v = (*v / 127.0).max(-1.0);
            }
        }
        DataType::U8 if quantised => {
            read!([u8; 4]);
            for v in &mut out {
                *v /= 255.0;
            }
        }
        DataType::I16 if quantised => {
            read!([i16; 4]);
            for v in &mut out {
                *v = (*v / 32767.0).max(-1.0);
            }
        }
        DataType::U16 if quantised => {
            read!([u16; 4]);
            for v in &mut out {
                *v /= 65535.0;
            }
        }
        other => return Err(format!("{other:?}, not floats")),
    }
    Ok(out)
}

/// The keys of a sampler for a `path`: how it interpolates, its times and its values. Anything
/// glTF calls malformed is a message, never a panic.
fn sampler_keys<'a, 's, F>(
    sampler: gltf::animation::Sampler<'a>,
    path: Path,
    data: F,
) -> Result<(Interpolation, Vec<f32>, Vec<f32>), String>
where
    F: Clone + Fn(gltf::Buffer<'a>) -> Option<&'s [u8]>,
{
    use gltf::animation::Interpolation as Gltf;
    let interpolation = match sampler.interpolation() {
        Gltf::Step => Interpolation::Step,
        Gltf::Linear => Interpolation::Linear,
        Gltf::CubicSpline => Interpolation::CubicSpline,
    };
    let times = floats(sampler.input(), Dimensions::Scalar, false, data.clone())
        .map_err(|e| format!("its key times are {e}"))?;
    if times.iter().any(|t| *t < 0.0) {
        return Err("a key time is negative".into());
    }
    if interpolation == Interpolation::CubicSpline && times.len() < 2 {
        return Err("a cubic spline needs two keys".into());
    }
    let rotation = path == Path::Rotation;
    let dims = if rotation {
        Dimensions::Vec4
    } else {
        Dimensions::Vec3
    };
    let values = floats(sampler.output(), dims, rotation, data)
        .map_err(|e| format!("its values are {e}"))?;
    let stride = interpolation.stride(path);
    if values.len() != times.len() * stride {
        return Err(format!(
            "it has {} keys but values for {}",
            times.len(),
            values.len() / stride
        ));
    }
    Ok((interpolation, times, values))
}

/// The clips of the file, their channels naming glTF nodes, and what was left out. A channel
/// that is malformed, or that moves nothing here (a morph target, a node that does not exist,
/// a node given as a matrix, a node outside the scene or one the scene does not reach once),
/// is left out with a warning, and so is an animation nothing is left of: the model still
/// loads. The nodes the kept channels name are what [`kept_nodes`] keeps apart.
fn read_clips<'a, 's, F>(
    doc: &'a gltf::Document,
    tree: &[Option<usize>],
    reached: &[u8],
    data: F,
) -> (Vec<Clip>, Vec<String>)
where
    F: Clone + Fn(gltf::Buffer<'a>) -> Option<&'s [u8]>,
{
    // The node and every node above it are each reached once.
    let once =
        |first: usize| std::iter::successors(Some(first), |i| tree[*i]).all(|i| reached[i] == 1);
    let raw = doc.as_json();
    let nodes = raw.nodes.len();
    let (mut clips, mut warnings) = (Vec::new(), Vec::new());
    for animation in doc.animations() {
        let name = animation.name().unwrap_or_default().to_string();
        let json = &raw.animations[animation.index()];
        let mut clip = Clip {
            name: name.clone(),
            duration: 0.0,
            channels: Vec::new(),
        };
        for (i, channel) in animation.channels().enumerate() {
            let target = channel.target();
            let path = match target.property() {
                Property::Translation => Path::Translation,
                Property::Rotation => Path::Rotation,
                Property::Scale => Path::Scale,
                Property::MorphTargetWeights => {
                    warnings.push(format!(
                        "the animation `{name}`: channel {i} moves morph targets, which are not drawn here; the channel is left out"
                    ));
                    continue;
                }
            };
            let index = json.channels[i].target.node.value();
            let what = format!("the animation `{name}`: channel {i} ({path:?} of node {index})");
            // The crate does not check a channel's node, and panics on a bad one later.
            if index >= nodes {
                warnings.push(format!(
                    "{what}: the node does not exist; the channel is left out"
                ));
                continue;
            }
            let node = doc.nodes().nth(index).expect("the index is in range");
            if matches!(node.transform(), Transform::Matrix { .. }) {
                warnings.push(format!(
                    "{what}: the node is given as a matrix, which has nothing to animate; the channel is left out"
                ));
                continue;
            }
            if reached[index] != 1 {
                warnings.push(format!(
                    "{what}: the scene reaches the node {} times, so it would not move in one place; the channel is left out",
                    reached[index]
                ));
                continue;
            }
            if !once(index) {
                warnings.push(format!(
                    "{what}: a node above it is reached more than once by the scene; the channel is left out"
                ));
                continue;
            }
            match sampler_keys(channel.sampler(), path, data.clone()) {
                Ok((interpolation, times, values)) => {
                    let ch = Channel {
                        node: index,
                        path,
                        interpolation,
                        times,
                        values,
                    };
                    if let Err(e) = ch.check(&what) {
                        warnings.push(format!("{e}; the channel is left out"));
                    } else {
                        clip.channels.push(ch);
                    }
                }
                Err(e) => warnings.push(format!("{what}: {e}; the channel is left out")),
            }
        }
        if clip.channels.is_empty() {
            warnings.push(format!(
                "the animation `{name}` is left out: nothing of it can move here"
            ));
            continue;
        }
        clip.duration = clip.end();
        if let Err(e) = clip.validate() {
            warnings.push(format!("the animation `{name}`: {e}; it is left out"));
            continue;
        }
        clips.push(clip);
    }
    (clips, warnings)
}

const IDENTITY: Matrix = [
    1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
];

/// What [`floats`] checks of an accessor before the crate's reader is trusted with it, for an
/// element of `item` bytes: not sparse, in an embedded buffer view that holds every element,
/// packed with a byte stride of at least the element, not empty.
fn view_of<'a, 's, F>(accessor: gltf::Accessor<'a>, item: usize, data: F) -> Result<(), String>
where
    F: Clone + Fn(gltf::Buffer<'a>) -> Option<&'s [u8]>,
{
    if accessor.sparse().is_some() {
        return Err("sparse, which is not read here".into());
    }
    let Some(view) = accessor.view() else {
        return Err("in no buffer view".into());
    };
    if data(view.buffer()).is_none() {
        return Err("in a buffer that is not embedded".into());
    }
    if accessor.count() == 0 {
        return Err("empty".into());
    }
    let stride = view.stride().unwrap_or(item);
    if stride < item {
        return Err(format!("packed with a byteStride of {stride} under {item}"));
    }
    let need =
        accessor.offset() as u64 + stride as u64 * (accessor.count() as u64 - 1) + item as u64;
    if need > view.length() as u64 {
        return Err("beyond their buffer view".into());
    }
    Ok(())
}

/// The 4x4 matrices of an accessor, column-major as glTF stores them, or a message.
fn matrices<'a, 's, F>(accessor: gltf::Accessor<'a>, data: F) -> Result<Vec<Matrix>, String>
where
    F: Clone + Fn(gltf::Buffer<'a>) -> Option<&'s [u8]>,
{
    if accessor.dimensions() != Dimensions::Mat4 || accessor.data_type() != DataType::F32 {
        return Err(format!(
            "{:?} of {:?}, not floating-point MAT4",
            accessor.dimensions(),
            accessor.data_type()
        ));
    }
    view_of(accessor.clone(), 64, data.clone())?;
    let mut out = Vec::with_capacity(accessor.count());
    for m in gltf::accessor::Iter::<[[f32; 4]; 4]>::new(accessor, data)
        .ok_or("beyond their buffer view")?
    {
        let mut flat = [0.0; 16];
        for (at, c) in m.iter().flatten().zip(&mut flat) {
            *c = *at;
        }
        out.push(flat);
    }
    Ok(out)
}

/// The joints of a `JOINTS_n` accessor: four a vertex, each an unsigned byte or an unsigned
/// short (what glTF allows), or a message.
fn joints_of<'a, 's, F>(accessor: gltf::Accessor<'a>, data: F) -> Result<Vec<[u16; 4]>, String>
where
    F: Clone + Fn(gltf::Buffer<'a>) -> Option<&'s [u8]>,
{
    if accessor.dimensions() != Dimensions::Vec4 {
        return Err(format!("{:?}, not Vec4", accessor.dimensions()));
    }
    let read = |accessor: gltf::Accessor<'a>, item: usize| view_of(accessor, item, data.clone());
    match accessor.data_type() {
        DataType::U8 => {
            read(accessor.clone(), 4)?;
            Ok(gltf::accessor::Iter::<[u8; 4]>::new(accessor, data)
                .ok_or("beyond their buffer view")?
                .map(|v| v.map(u16::from))
                .collect())
        }
        DataType::U16 => {
            read(accessor.clone(), 8)?;
            Ok(gltf::accessor::Iter::<[u16; 4]>::new(accessor, data)
                .ok_or("beyond their buffer view")?
                .collect())
        }
        other => Err(format!(
            "{other:?}, not an unsigned byte or an unsigned short"
        )),
    }
}

/// The weights of a `WEIGHTS_n` accessor: four a vertex, 0 or more. Floats as they are; a
/// normalised unsigned byte or short scaled to 0..1, as glTF normalises them.
fn weights_of<'a, 's, F>(accessor: gltf::Accessor<'a>, data: F) -> Result<Vec<[f32; 4]>, String>
where
    F: Clone + Fn(gltf::Buffer<'a>) -> Option<&'s [u8]>,
{
    if accessor.dimensions() != Dimensions::Vec4 {
        return Err(format!("{:?}, not Vec4", accessor.dimensions()));
    }
    let beyond = || "beyond their buffer view".to_string();
    macro_rules! weights {
        ($t:ty, $item:expr, $scale:expr) => {{
            view_of(accessor.clone(), $item, data.clone())?;
            Ok(gltf::accessor::Iter::<[$t; 4]>::new(accessor, data)
                .ok_or_else(beyond)?
                .map(|v| v.map(|c| f32::from(c) / $scale))
                .collect())
        }};
    }
    match accessor.data_type() {
        DataType::F32 => weights!(f32, 16, 1.0),
        DataType::U8 => weights!(u8, 4, 255.0),
        DataType::U16 => weights!(u16, 8, 65535.0),
        other => Err(format!(
            "{other:?}, not floats, an unsigned byte or an unsigned short"
        )),
    }
}

/// How a primitive of a skinned mesh is bound ([`bind`]).
#[derive(Clone, Debug, PartialEq)]
pub struct Binding {
    /// Per vertex: its four joints, indices into the skin's joints.
    pub joints: Vec<[u16; 4]>,
    /// Per vertex: their weights.
    pub weights: Vec<[f32; 4]>,
    /// The most influences (a weight above 0) a vertex has in the file.
    pub most: usize,
    /// Whether any vertex had more than four, and keeps its four largest, renormalised.
    pub cut: bool,
}

/// How a primitive of a skinned mesh is bound: per vertex its four joints and weights, the most
/// influences (a weight above 0) a vertex has in the file, and whether any was cut. A vertex
/// with more than four keeps its four largest influences, renormalised. A primitive without
/// skin attributes is bound to joint 0 alone, as glTF defaults it (said in `warnings`). A
/// malformed accessor, a weight that is negative or not finite, or a joint the skin has not
/// is broken geometry: a message.
fn bind<'a, 's, F>(
    p: &gltf::Primitive<'a>,
    vertices: usize,
    joints: usize,
    data: F,
    warnings: &mut Vec<String>,
    what: &str,
) -> Result<Binding, String>
where
    F: Clone + Fn(gltf::Buffer<'a>) -> Option<&'s [u8]>,
{
    use gltf::mesh::Semantic;
    if p.get(&Semantic::Joints(0)).is_none() && p.get(&Semantic::Weights(0)).is_none() {
        warnings.push(format!(
            "{what}: a primitive without JOINTS_0 and WEIGHTS_0 is bound to joint 0 alone, as glTF defaults it"
        ));
        return Ok(Binding {
            joints: vec![[0; 4]; vertices],
            weights: vec![[1.0, 0.0, 0.0, 0.0]; vertices],
            most: 1,
            cut: false,
        });
    }
    // JOINTS_0 with WEIGHTS_0, JOINTS_1 with WEIGHTS_1, ...: complete sets only.
    let mut sets = Vec::new();
    for n in 0..8 {
        match (p.get(&Semantic::Joints(n)), p.get(&Semantic::Weights(n))) {
            (None, None) => break,
            (Some(j), Some(w)) => sets.push((n, j, w)),
            (Some(_), None) => return Err(format!("{what}: JOINTS_{n} without WEIGHTS_{n}")),
            (None, Some(_)) => return Err(format!("{what}: WEIGHTS_{n} without JOINTS_{n}")),
        }
    }
    let mut all: Vec<Vec<(u16, f32)>> = vec![Vec::new(); vertices];
    for (n, j, w) in sets {
        let joints =
            joints_of(j, data.clone()).map_err(|e| format!("{what}: its JOINTS_{n} are {e}"))?;
        let weights =
            weights_of(w, data.clone()).map_err(|e| format!("{what}: its WEIGHTS_{n} are {e}"))?;
        if joints.len() != vertices || weights.len() != vertices {
            return Err(format!(
                "{what}: its skin attributes differ in length from its positions"
            ));
        }
        for (v, (j, w)) in all.iter_mut().zip(joints.iter().zip(&weights)) {
            for k in 0..4 {
                if w[k] != 0.0 {
                    v.push((j[k], w[k]));
                }
            }
        }
    }
    let (mut most, mut cut) = (1, false);
    let (mut out_joints, mut out_weights) =
        (Vec::with_capacity(vertices), Vec::with_capacity(vertices));
    let mut influences = Vec::new();
    for v in &mut all {
        if let Some((_, w)) = v.iter().find(|(_, w)| !w.is_finite() || *w < 0.0) {
            return Err(format!(
                "{what}: a skin weight is {w}: negative or not finite"
            ));
        }
        most = most.max(v.len());
        influences.clear();
        influences.append(v);
        if influences.len() > 4 {
            cut = true;
            influences.sort_by(|a, b| b.1.total_cmp(&a.1));
            influences.truncate(4);
            let sum: f32 = influences.iter().map(|x| x.1).sum();
            if sum > 0.0 {
                for x in &mut influences {
                    x.1 /= sum;
                }
            }
        }
        let (mut j, mut w) = ([0; 4], [0.0; 4]);
        for (k, (jj, ww)) in influences.iter().enumerate() {
            if *jj as usize >= joints {
                return Err(format!(
                    "{what}: a vertex hangs on joint {jj} of a skin with {joints} joints"
                ));
            }
            j[k] = *jj;
            w[k] = *ww;
        }
        out_joints.push(j);
        out_weights.push(w);
    }
    Ok(Binding {
        joints: out_joints,
        weights: out_weights,
        most,
        cut,
    })
}

/// A skin as a warning names it: by its name, or by its index alone without one.
fn named_skin(skin: &Skin) -> String {
    if skin.name.is_empty() {
        "the skin".to_string()
    } else {
        format!("the skin `{}`", skin.name)
    }
}

/// A node as a warning names it: by its name and index, or by its index alone without one.
fn named(node: gltf::Node) -> String {
    match node.name() {
        Some(name) => format!("node `{name}` ({})", node.index()),
        None => format!("node {}", node.index()),
    }
}

/// The skins a node with a mesh uses: their joints and inverse bind matrices, by their index
/// in the file (a skin no such node uses is empty). The joints are glTF nodes here; [`parse`]
/// names the parts by them. More joints than a palette holds, an inverse bind matrix accessor
/// that is not one matrix per joint or not finite: a message, as broken geometry is.
fn read_skins<'a, 's, F>(doc: &'a gltf::Document, data: F) -> Result<Vec<Skin>, String>
where
    F: Clone + Fn(gltf::Buffer<'a>) -> Option<&'s [u8]>,
{
    let mut skins = vec![Skin::default(); doc.skins().count()];
    for skin in doc.skins() {
        let name = skin.name().unwrap_or_default().to_string();
        let called = |what: &str| {
            if name.is_empty() {
                format!("the skin {what} ({})", skin.index())
            } else {
                format!("the skin `{name}` ({})", skin.index())
            }
        };
        let used = doc
            .nodes()
            .any(|n| n.skin().is_some_and(|s| s.index() == skin.index()));
        if !used {
            continue;
        }
        let joints: Vec<usize> = skin.joints().map(|n| n.index()).collect();
        if joints.is_empty() {
            return Err(format!("{} has no joints", called("")));
        }
        if joints.len() > MAX_JOINTS {
            return Err(format!(
                "{} has {} joints: at most {MAX_JOINTS}, what a joint palette holds",
                called(""),
                joints.len()
            ));
        }
        let inverse_bind = match skin.inverse_bind_matrices() {
            // Without them the matrices were applied to the vertices already.
            None => vec![IDENTITY; joints.len()],
            Some(accessor) => {
                let matrices = matrices(accessor, data.clone())
                    .map_err(|e| format!("{}: its inverse bind matrices are {e}", called("")))?;
                if matrices.len() != joints.len() {
                    return Err(format!(
                        "{} has {} joints but {} inverse bind matrices",
                        called(""),
                        joints.len(),
                        matrices.len()
                    ));
                }
                if matrices.iter().flatten().any(|c| !c.is_finite()) {
                    return Err(format!(
                        "{}: an inverse bind matrix is not finite",
                        called("")
                    ));
                }
                matrices
            }
        };
        skins[skin.index()] = Skin {
            name,
            joints,
            inverse_bind,
            influences_max: 0,
            meshes: Vec::new(),
        };
    }
    Ok(skins)
}

/// Where the walk is: the node, its matrix in model space, and when it lies under a part, that
/// part and the matrix from the part's node down to the node's parent.
type Frame<'a> = (gltf::Node<'a>, Mat4, Option<(usize, Mat4)>);

/// A file's material. Ambient occlusion comes from `occlusionTexture` alone, with its
/// `strength` (glTF 2.0, "Occlusion"): the red channel of `metallicRoughnessTexture` is
/// undefined in glTF, and exporters fill it with 0 or 1, so it is read only when the
/// `occlusionTexture` is that same image (a packed ORM, as TextureCraft writes one). On another
/// image it goes to the renderer's own occlusion slot.
fn material_of(m: gltf::Material) -> GlbMaterial {
    let pbr = m.pbr_metallic_roughness();
    let name = m.name().unwrap_or_default().to_string();
    let lower = name.to_lowercase();
    let image = |t: gltf::texture::Texture| t.source().index();
    let orm_image = pbr.metallic_roughness_texture().map(|i| image(i.texture()));
    let occlusion = m.occlusion_texture().map(|i| image(i.texture()));
    GlbMaterial {
        base_color: pbr.base_color_factor(),
        metallic: pbr.metallic_factor(),
        roughness: pbr.roughness_factor(),
        base_image: pbr.base_color_texture().map(|i| image(i.texture())),
        normal_image: m.normal_texture().map(|i| image(i.texture())),
        normal_scale: m.normal_texture().map_or(1.0, |n| n.scale()),
        orm_image,
        orm_ao: occlusion.is_some() && occlusion == orm_image,
        occlusion_image: occlusion.filter(|i| Some(*i) != orm_image),
        occlusion_strength: m.occlusion_texture().map_or(1.0, |o| o.strength()),
        emissive: m.emissive_factor(),
        emissive_strength: m.emissive_strength().unwrap_or(1.0),
        alpha: match m.alpha_mode() {
            gltf::material::AlphaMode::Opaque => Alpha::Opaque,
            gltf::material::AlphaMode::Mask => Alpha::Mask(m.alpha_cutoff().unwrap_or(0.5)),
            gltf::material::AlphaMode::Blend => Alpha::Blend,
        },
        double_sided: m.double_sided(),
        glass: lower.contains("glass") || m.transmission().is_some(),
        emitter: lower.ends_with("_emitter"),
        name,
    }
}

pub fn parse(bytes: &[u8]) -> Result<Glb, String> {
    let gltf = gltf::Gltf::from_slice(bytes).map_err(|e| format!("not a GLB: {e}"))?;
    let doc = &gltf.document;
    let blob = gltf.blob.as_deref();
    let data = |b: gltf::Buffer| match b.source() {
        gltf::buffer::Source::Bin => blob,
        gltf::buffer::Source::Uri(_) => None,
    };

    let mut out = Glb::default();
    for img in doc.images() {
        let gltf::image::Source::View { view, .. } = img.source() else {
            return Err("an image is not embedded".into());
        };
        let buf = data(view.buffer()).ok_or("an image has no data")?;
        let bytes = buf
            .get(view.offset()..view.offset() + view.length())
            .ok_or("an image lies outside the file")?;
        out.images.push(bytes.to_vec());
    }
    for m in doc.materials() {
        out.materials.push(material_of(m));
    }
    // A primitive without a material uses this one.
    let default_material = out.materials.len();
    out.materials.push(GlbMaterial::default());

    let scene = doc
        .default_scene()
        .or_else(|| doc.scenes().next())
        .ok_or("the file has no scene")?;
    let (tree, reached) = tree_of(doc, scene.clone())?;
    let (mut clips, mut animation_warnings) = read_clips(doc, &tree, &reached, data);
    let mut skins = read_skins(doc, data)?;
    let mut cut = vec![false; skins.len()];
    // The joints are nodes of the rig too: the clips move them, and they pose the skinned
    // meshes, whether or not a clip moves them.
    let moved: HashSet<usize> = clips
        .iter()
        .flat_map(|c| c.channels.iter().map(|ch| ch.node))
        .chain(skins.iter().flat_map(|s| s.joints.iter().copied()))
        .collect();
    let kept = kept_nodes(doc, &tree, &moved);
    let part_of: HashMap<usize, usize> = kept.iter().enumerate().map(|(i, n)| (*n, i)).collect();
    let mut parts: Vec<AnimatedPart> = kept
        .iter()
        .map(|&n| {
            let node = doc.nodes().nth(n);
            let (translation, rotation, scale, name) = node.map_or(
                ([0.0; 3], [0.0, 0.0, 0.0, 1.0], [1.0; 3], String::new()),
                |n| {
                    let (t, r, s) = n.transform().decomposed();
                    (t, r, s, n.name().unwrap_or_default().to_string())
                },
            );
            AnimatedPart {
                node: n,
                name,
                prims: Vec::new(),
                rest: Trs {
                    translation,
                    rotation,
                    scale,
                },
                parent: std::iter::successors(tree[n], |p| tree[*p])
                    .find_map(|a| part_of.get(&a).copied()),
            }
        })
        .collect();

    // A node an animation keeps opens its part at its own origin; a node under one is taken
    // relative to it; every other node is merged in model space, as always.
    let mut stack: Vec<Frame> = scene.nodes().map(|n| (n, Mat4::IDENTITY, None)).collect();
    while let Some((node, parent_xf, frame)) = stack.pop() {
        let local = Mat4::from_cols_array_2d(&node.transform().matrix());
        let model_xf = parent_xf * local;
        let (xf, under, into) = match (part_of.get(&node.index()).copied(), frame) {
            (Some(part), _) => (Mat4::IDENTITY, Some((part, Mat4::IDENTITY)), Some(part)),
            (None, Some((part, base))) => (base * local, Some((part, base * local)), Some(part)),
            (None, None) => (model_xf, None, None),
        };
        stack.extend(node.children().map(|c| (c, model_xf, under)));
        let Some(mesh) = node.mesh() else {
            continue;
        };
        // A node with a skin: its mesh is skinned, its primitives in bind space whatever the
        // node's transform is (glTF ignores it for a skinned mesh).
        let skin = node.skin().map(|s| s.index());
        for p in mesh.primitives() {
            if p.mode() != gltf::mesh::Mode::Triangles {
                continue;
            }
            let r = p.reader(data);
            let Some(pos) = r.read_positions() else {
                continue;
            };
            let pos: Vec<[f32; 3]> = pos.collect();
            let indices: Vec<u32> = match r.read_indices() {
                Some(i) => i.into_u32().collect(),
                None => (0..pos.len() as u32).collect(),
            };
            if indices.iter().any(|&i| i as usize >= pos.len()) {
                return Err("an index points past the vertices".into());
            }
            let normals: Vec<[f32; 3]> = match r.read_normals() {
                Some(n) => n.collect(),
                None => smooth_normals(&pos, &indices),
            };
            let uvs: Vec<[f32; 2]> = match r.read_tex_coords(0) {
                Some(t) => t.into_f32().collect(),
                None => vec![[0.0; 2]; pos.len()],
            };
            if normals.len() != pos.len() || uvs.len() != pos.len() {
                return Err("vertex attributes differ in length".into());
            }
            let material = p.material().index().unwrap_or(default_material);
            if let Some(si) = skin {
                let bound = bind(
                    &p,
                    pos.len(),
                    skins[si].joints.len(),
                    data,
                    &mut animation_warnings,
                    &named(node.clone()),
                )?;
                skins[si].influences_max = skins[si].influences_max.max(bound.most);
                cut[si] |= bound.cut;
                let entry = match skins[si].meshes.iter().position(|m| m.node == node.index()) {
                    Some(i) => i,
                    None => {
                        // Drawn through the node's transform, the palette in its space: both
                        // need the inverse.
                        let inverse = model_xf.inverse();
                        if model_xf.determinant() == 0.0
                            || inverse.to_cols_array().iter().any(|c| !c.is_finite())
                        {
                            return Err(format!(
                                "{} of a skinned mesh has a transform that cannot be inverted",
                                named(node.clone())
                            ));
                        }
                        skins[si].meshes.push(SkinnedMesh {
                            node: node.index(),
                            name: node.name().unwrap_or_default().to_string(),
                            space: model_xf.to_cols_array(),
                            space_inverse: inverse.to_cols_array(),
                            prims: Vec::new(),
                        });
                        skins[si].meshes.len() - 1
                    }
                };
                // The node's transform is the instance matrix: a node that mirrors turns the
                // winding, as `merge` does for a plain mesh.
                let indices = if model_xf.determinant() < 0.0 {
                    turned(&indices)
                } else {
                    indices
                };
                skins[si].meshes[entry].prims.push(SkinnedPrim {
                    material,
                    positions: pos,
                    normals,
                    uvs,
                    indices,
                    joints: bound.joints,
                    weights: bound.weights,
                });
                continue;
            }
            if p.get(&gltf::mesh::Semantic::Joints(0)).is_some() {
                animation_warnings.push(format!(
                    "{}: a primitive with skin attributes on a node without a skin is drawn unskinned, where its node has it",
                    named(node.clone())
                ));
            }
            match into {
                Some(part) => merge(
                    &mut parts[part].prims,
                    material,
                    &pos,
                    &normals,
                    &uvs,
                    &indices,
                    xf,
                ),
                None => merge(&mut out.prims, material, &pos, &normals, &uvs, &indices, xf),
            }
        }
    }
    out.prims.retain(|p| !p.indices.is_empty());
    for part in &mut parts {
        part.prims.retain(|p| !p.indices.is_empty());
    }
    if out.prims.is_empty()
        && parts.iter().all(|p| p.prims.is_empty())
        && skins.iter().all(|s| s.meshes.is_empty())
    {
        return Err("the file has no triangles".into());
    }
    out.parts = parts;
    // The channels and the skins' joints now name parts instead of nodes.
    for ch in clips.iter_mut().flat_map(|c| c.channels.iter_mut()) {
        ch.node = part_of[&ch.node];
    }
    for joint in skins.iter_mut().flat_map(|s| s.joints.iter_mut()) {
        *joint = part_of[joint];
    }
    for (skin, cut) in skins.iter().zip(cut) {
        if cut {
            animation_warnings.push(format!(
                "{}: up to {} influences a vertex; the four largest are kept, renormalised",
                named_skin(skin),
                skin.influences_max
            ));
        }
    }
    let used = skins.iter().filter(|s| !s.meshes.is_empty()).count();
    if used > 1 {
        animation_warnings.push(format!(
            "the file has {used} skins: `skin` of query.clips tells of the first"
        ));
    }
    skins.retain(|s| !s.meshes.is_empty());
    out.skins = skins;
    out.clips = clips;
    out.animation_warnings = animation_warnings;
    Ok(out)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::{Value, json};

    /// `doc` as the JSON chunk and `bin` as the BIN chunk of a GLB.
    fn pack(doc: &Value, bin: &[u8]) -> Vec<u8> {
        let mut j = serde_json::to_vec(doc).expect("json");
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
        out.extend(bin);
        out
    }

    /// A GLB with one triangle under a node that moves it up by 2 m, with an emitter material.
    fn glb(translation: [f32; 3], material_name: &str) -> Vec<u8> {
        let mut bin = Vec::new();
        for v in [[0.0f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]] {
            for c in v {
                bin.extend(c.to_le_bytes());
            }
        }
        pack(
            &json!({
                "asset": {"version": "2.0"},
                "scene": 0,
                "scenes": [{"nodes": [0]}],
                "nodes": [{"mesh": 0, "translation": translation}],
                "meshes": [{"primitives": [{"attributes": {"POSITION": 0}, "material": 0}]}],
                "materials": [{
                    "name": material_name,
                    "alphaMode": "MASK", "alphaCutoff": 0.3, "doubleSided": true,
                    "emissiveFactor": [1.0, 0.5, 0.0],
                    "extensions": {"KHR_materials_emissive_strength": {"emissiveStrength": 4.0}}
                }],
                "accessors": [{"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3",
                               "min": [0.0, 0.0, 0.0], "max": [1.0, 1.0, 0.0]}],
                "bufferViews": [{"buffer": 0, "byteLength": 36}],
                "buffers": [{"byteLength": 36}],
                "extensionsUsed": ["KHR_materials_emissive_strength"]
            }),
            &bin,
        )
    }

    #[test]
    fn applies_node_transforms_and_reads_material_flags() {
        let g = parse(&glb([0.0, 2.0, 0.0], "lamp_emitter")).unwrap();
        assert_eq!(g.prims.len(), 1);
        assert_eq!(g.prims[0].positions[0], [0.0, 2.0, 0.0]);
        assert_eq!(g.prims[0].indices, vec![0, 1, 2]);
        // no normals in the file: computed, facing +Z
        assert!(g.prims[0].normals[0][2] > 0.99);
        let m = &g.materials[0];
        assert!(m.emitter && m.double_sided && !m.glass);
        assert_eq!(m.alpha, Alpha::Mask(0.3));
        assert_eq!(m.emissive_strength, 4.0);
    }

    #[test]
    fn recognises_glass_by_name_and_rejects_garbage() {
        assert!(parse(&glb([0.0; 3], "Window_Glass")).unwrap().materials[0].glass);
        assert!(parse(b"not a glb").is_err());
    }

    /// A GLB with one triangle, the given materials and embedded pictures (a PNG signature
    /// each: the pictures stay encoded): one picture per distinct number in `sources`, and one
    /// texture per entry of `sources`, over the picture of that number.
    fn textured_glb(materials: Value, sources: &[usize]) -> Vec<u8> {
        const PNG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        let images = sources.iter().copied().max().unwrap_or(0) + 1;
        let mut bin = Vec::new();
        for v in [[0.0f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]] {
            for c in v {
                bin.extend(c.to_le_bytes());
            }
        }
        let mut views = vec![json!({"buffer": 0, "byteLength": 36})];
        for _ in 0..images {
            views.push(json!({"buffer": 0, "byteOffset": bin.len(), "byteLength": PNG.len()}));
            bin.extend(PNG);
        }
        pack(
            &json!({
                "asset": {"version": "2.0"},
                "scene": 0,
                "scenes": [{"nodes": [0]}],
                "nodes": [{"mesh": 0}],
                "meshes": [{"primitives": [{"attributes": {"POSITION": 0}, "material": 0}]}],
                "materials": materials,
                "accessors": [{"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3",
                               "min": [0.0, 0.0, 0.0], "max": [1.0, 1.0, 0.0]}],
                "bufferViews": views,
                "buffers": [{"byteLength": bin.len()}],
                "images": (0..images)
                    .map(|i| json!({"bufferView": i + 1, "mimeType": "image/png"}))
                    .collect::<Vec<_>>(),
                "textures": sources.iter().map(|s| json!({"source": s})).collect::<Vec<_>>(),
            }),
            &bin,
        )
    }

    /// glTF leaves the red channel of `metallicRoughnessTexture` undefined: without an
    /// `occlusionTexture` there is no ambient occlusion, whatever an exporter put there.
    #[test]
    fn without_an_occlusion_texture_the_orm_red_is_not_occlusion() {
        let g = parse(&textured_glb(
            json!([{"name": "A", "pbrMetallicRoughness": {"metallicRoughnessTexture": {"index": 0}}}]),
            &[0],
        ))
        .unwrap();
        let m = &g.materials[0];
        assert_eq!(m.orm_image, Some(0));
        assert!(!m.orm_ao, "the red channel is undefined in glTF");
        assert_eq!(m.occlusion_image, None);
        assert_eq!(m.occlusion_strength, 1.0);
        assert_eq!((m.normal_image, m.normal_scale), (None, 1.0));
        // The material of a primitive without one does not read its maps' red either.
        assert!(!g.materials[1].orm_ao);
    }

    /// An `occlusionTexture` on the image of the `metallicRoughnessTexture` (a packed ORM, as
    /// TextureCraft writes one): the one sample's red channel is the occlusion, with the strength.
    #[test]
    fn an_occlusion_texture_on_the_orm_image_is_its_red_channel_with_the_strength() {
        let shared = json!({
            "name": "B",
            "pbrMetallicRoughness": {"metallicRoughnessTexture": {"index": 0}},
            "occlusionTexture": {"index": 0, "strength": 0.6},
        });
        let g = parse(&textured_glb(json!([shared]), &[0])).unwrap();
        let m = &g.materials[0];
        assert!(m.orm_ao);
        assert_eq!((m.orm_image, m.occlusion_image), (Some(0), None));
        assert_eq!(m.occlusion_strength, 0.6);
        // The same picture through another texture is the same image.
        let other_texture = json!({
            "name": "B",
            "pbrMetallicRoughness": {"metallicRoughnessTexture": {"index": 0}},
            "occlusionTexture": {"index": 1},
        });
        let g = parse(&textured_glb(json!([other_texture]), &[0, 0])).unwrap();
        let m = &g.materials[0];
        assert_eq!(g.images.len(), 1);
        assert!(m.orm_ao, "one picture, two textures");
        assert_eq!((m.occlusion_image, m.occlusion_strength), (None, 1.0));
    }

    /// An `occlusionTexture` on another image: that image shades from the renderer's own occlusion
    /// slot, and the packed map's red channel is left alone. Without a strength it is 1.
    #[test]
    fn an_occlusion_texture_on_another_image_goes_to_the_occlusion_slot() {
        let g = parse(&textured_glb(
            json!([
                {
                    "name": "C",
                    "pbrMetallicRoughness": {"metallicRoughnessTexture": {"index": 0}},
                    "occlusionTexture": {"index": 1, "strength": 0.8},
                },
                {"name": "E", "occlusionTexture": {"index": 1}},
            ]),
            &[0, 1],
        ))
        .unwrap();
        let m = &g.materials[0];
        assert!(!m.orm_ao);
        assert_eq!((m.orm_image, m.occlusion_image), (Some(0), Some(1)));
        assert_eq!(m.occlusion_strength, 0.8);
        let e = &g.materials[1];
        assert_eq!((e.orm_image, e.orm_ao), (None, false));
        assert_eq!((e.occlusion_image, e.occlusion_strength), (Some(1), 1.0));
    }

    #[test]
    fn the_normal_texture_scale_is_read() {
        let g = parse(&textured_glb(
            json!([{"name": "D", "normalTexture": {"index": 0, "scale": 0.5}}]),
            &[0],
        ))
        .unwrap();
        let m = &g.materials[0];
        assert_eq!((m.normal_image, m.normal_scale), (Some(0), 0.5));
    }

    /// The loader as it was before animations were read: every node's triangles flattened into
    /// model space. The reference for a model without animations.
    fn flat_parse(bytes: &[u8]) -> Result<Glb, String> {
        let gltf = gltf::Gltf::from_slice(bytes).map_err(|e| format!("not a GLB: {e}"))?;
        let doc = &gltf.document;
        let blob = gltf.blob.as_deref();
        let data = |b: gltf::Buffer| match b.source() {
            gltf::buffer::Source::Bin => blob,
            gltf::buffer::Source::Uri(_) => None,
        };

        let mut out = Glb::default();
        for img in doc.images() {
            let gltf::image::Source::View { view, .. } = img.source() else {
                return Err("an image is not embedded".into());
            };
            let buf = data(view.buffer()).ok_or("an image has no data")?;
            let bytes = buf
                .get(view.offset()..view.offset() + view.length())
                .ok_or("an image lies outside the file")?;
            out.images.push(bytes.to_vec());
        }
        for m in doc.materials() {
            out.materials.push(material_of(m));
        }
        // A primitive without a material uses this one.
        let default_material = out.materials.len();
        out.materials.push(GlbMaterial::default());

        let scene = doc
            .default_scene()
            .or_else(|| doc.scenes().next())
            .ok_or("the file has no scene")?;
        let mut stack: Vec<(gltf::Node, Mat4)> =
            scene.nodes().map(|n| (n, Mat4::IDENTITY)).collect();
        while let Some((node, parent)) = stack.pop() {
            let xf = parent * Mat4::from_cols_array_2d(&node.transform().matrix());
            stack.extend(node.children().map(|c| (c, xf)));
            let Some(mesh) = node.mesh() else { continue };
            let normal_xf = Mat3::from_mat4(xf).inverse().transpose();
            let flip = xf.determinant() < 0.0;
            for p in mesh.primitives() {
                if p.mode() != gltf::mesh::Mode::Triangles {
                    continue;
                }
                let r = p.reader(data);
                let Some(pos) = r.read_positions() else {
                    continue;
                };
                let pos: Vec<[f32; 3]> = pos.collect();
                let mut indices: Vec<u32> = match r.read_indices() {
                    Some(i) => i.into_u32().collect(),
                    None => (0..pos.len() as u32).collect(),
                };
                if indices.iter().any(|&i| i as usize >= pos.len()) {
                    return Err("an index points past the vertices".into());
                }
                let normals: Vec<[f32; 3]> = match r.read_normals() {
                    Some(n) => n.collect(),
                    None => smooth_normals(&pos, &indices),
                };
                let uvs: Vec<[f32; 2]> = match r.read_tex_coords(0) {
                    Some(t) => t.into_f32().collect(),
                    None => vec![[0.0; 2]; pos.len()],
                };
                if normals.len() != pos.len() || uvs.len() != pos.len() {
                    return Err("vertex attributes differ in length".into());
                }
                let material = p.material().index().unwrap_or(default_material);
                let at = match out.prims.iter().position(|q| q.material == material) {
                    Some(i) => i,
                    None => {
                        out.prims.push(Prim {
                            material,
                            ..Default::default()
                        });
                        out.prims.len() - 1
                    }
                };
                let dst = &mut out.prims[at];
                let base = dst.positions.len() as u32;
                dst.positions.extend(
                    pos.iter()
                        .map(|&q| xf.transform_point3(Vec3::from(q)).to_array()),
                );
                dst.normals.extend(
                    normals
                        .iter()
                        .map(|&n| (normal_xf * Vec3::from(n)).normalize_or(Vec3::Y).to_array()),
                );
                dst.uvs.extend(uvs);
                if flip {
                    for t in indices.as_chunks_mut::<3>().0 {
                        t.swap(1, 2);
                    }
                }
                dst.indices.extend(indices.iter().map(|i| i + base));
            }
        }
        out.prims.retain(|p| !p.indices.is_empty());
        if out.prims.is_empty() {
            return Err("the file has no triangles".into());
        }
        Ok(out)
    }

    const A: [[f32; 3]; 3] = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]];
    const B: [[f32; 3]; 3] = [[2.0, 0.0, 0.0], [3.0, 0.0, 0.0], [2.0, 1.0, 0.0]];
    const C: [[f32; 3]; 3] = [[0.0, 0.0, 1.0], [0.0, 1.0, 1.0], [1.0, 0.0, 1.0]];
    /// The sine and the cosine of 45 degrees.
    const Q: f32 = std::f32::consts::FRAC_1_SQRT_2;

    /// A triangle as the loader hands it out when nothing moves it: at its own place, its
    /// normal facing +Z (computed, the file has none), no UVs.
    fn as_is(p: [[f32; 3]; 3]) -> Prim {
        Prim {
            material: 0,
            positions: p.to_vec(),
            normals: vec![[0.0, 0.0, 1.0]; 3],
            uvs: vec![[0.0; 2]; 3],
            indices: vec![0, 1, 2],
        }
    }

    /// One track of an animation [`Builder::animation_of`] makes: the node, the path, the
    /// interpolation, the key times and the values.
    type Track<'a> = (usize, &'a str, &'a str, &'a [f32], &'a [f32]);

    /// A GLB under construction for the tests: triangles, a node tree, materials and animations,
    /// all in one BIN chunk. Every node no node lists as a child is a root.
    #[derive(Default)]
    pub(crate) struct Builder {
        bin: Vec<u8>,
        accessors: Vec<Value>,
        views: Vec<Value>,
        nodes: Vec<Value>,
        meshes: Vec<Value>,
        materials: Vec<Value>,
        animations: Vec<Value>,
        skins: Vec<Value>,
    }

    impl Builder {
        /// No triangles yet, and one material named `material` (an emitter when it ends in
        /// `_emitter`, as the fixtures' are).
        pub(crate) fn new(material: &str) -> Self {
            Self {
                materials: vec![json!({
                    "name": material, "alphaMode": "MASK", "alphaCutoff": 0.3, "doubleSided": true,
                    "emissiveFactor": [1.0, 0.5, 0.0],
                    "extensions": {"KHR_materials_emissive_strength": {"emissiveStrength": 4.0}}
                })],
                ..Default::default()
            }
        }

        /// `bytes` as an accessor of `component` values (5126 float, 5123 unsigned short,
        /// 5121 unsigned byte), `ty` wide, `normalized` or not, over a new buffer view, with
        /// the `min` and `max` glTF asks of a position or a key time.
        fn accessor(&mut self, component: u32, ty: &str, normalized: bool, bytes: &[u8]) -> usize {
            let width = match ty {
                "SCALAR" => 1,
                "VEC2" => 2,
                "VEC3" => 3,
                "MAT4" => 16,
                _ => 4,
            };
            // Floats are 4 bytes, 16-bit integers 2, bytes 1.
            let size = match component {
                5126 => 4,
                5121 => 1,
                _ => 2,
            };
            while !self.bin.len().is_multiple_of(4) {
                self.bin.push(0);
            }
            let at = self.bin.len();
            self.bin.extend(bytes);
            self.views
                .push(json!({"buffer": 0, "byteOffset": at, "byteLength": bytes.len()}));
            let values: Vec<f32> = bytes
                .chunks_exact(size)
                .map(|b| match size {
                    4 => f32::from_le_bytes(b.try_into().expect("four bytes")),
                    2 => u16::from_le_bytes(b.try_into().expect("two bytes")) as f32,
                    _ => u8::from_le_bytes(b.try_into().expect("one byte")) as f32,
                })
                .collect();
            // Per component the least and the greatest finite value (JSON carries no NaN).
            let (mut min, mut max) = (Vec::new(), Vec::new());
            for c in 0..width {
                let column: Vec<f32> = (c..values.len())
                    .step_by(width)
                    .filter_map(|i| values[i].is_finite().then_some(values[i]))
                    .collect();
                let lo = column.first().copied().unwrap_or(0.0);
                min.push(column.iter().fold(lo, |m, v| m.min(*v)));
                max.push(column.iter().fold(lo, |m, v| m.max(*v)));
            }
            self.accessors.push(json!({
                "bufferView": self.views.len() - 1, "componentType": component,
                "count": bytes.len() / size / width, "type": ty, "normalized": normalized,
                "min": min, "max": max,
            }));
            self.accessors.len() - 1
        }

        /// `v` as a float accessor of type `ty` (`SCALAR`, `VEC3` or `VEC4`); the accessor's index.
        pub(crate) fn floats(&mut self, ty: &str, v: &[f32]) -> usize {
            let bytes: Vec<u8> = v.iter().flat_map(|f| f.to_le_bytes()).collect();
            self.accessor(5126, ty, false, &bytes)
        }

        /// `v` as normalised 16-bit integers of type `ty` (a quantised rotation).
        pub(crate) fn shorts(&mut self, ty: &str, v: &[u16]) -> usize {
            let bytes: Vec<u8> = v.iter().flat_map(|f| f.to_le_bytes()).collect();
            self.accessor(5122, ty, true, &bytes)
        }

        /// `v` as unsigned bytes of type `ty`, `normalized` or not; the accessor's index.
        pub(crate) fn bytes(&mut self, ty: &str, normalized: bool, v: &[u8]) -> usize {
            self.accessor(5121, ty, normalized, v)
        }

        /// `v` as unsigned shorts of type `ty`, `normalized` or not; the accessor's index.
        pub(crate) fn ushorts(&mut self, ty: &str, normalized: bool, v: &[u16]) -> usize {
            let bytes: Vec<u8> = v.iter().flat_map(|f| f.to_le_bytes()).collect();
            self.accessor(5123, ty, normalized, &bytes)
        }

        /// A skin named `name`, its `joints` (nodes) bound with `inverse_bind` (column-major,
        /// one per joint; the identity without); the skin's index.
        pub(crate) fn skin(
            &mut self,
            name: &str,
            joints: &[usize],
            inverse_bind: Option<&[Matrix]>,
        ) -> usize {
            let mut skin = json!({"name": name, "joints": joints});
            if let Some(m) = inverse_bind {
                let flat: Vec<f32> = m.iter().flat_map(|m| m.iter().copied()).collect();
                skin["inverseBindMatrices"] = json!(self.floats("MAT4", &flat));
            }
            self.skins.push(skin);
            self.skins.len() - 1
        }

        /// A skinned mesh: one primitive of the triangles `positions` (three a triangle, in
        /// order), every vertex bound by the attribute `sets` (`JOINTS_n` and `WEIGHTS_n`, as
        /// accessor indices); the mesh's index.
        pub(crate) fn skinned_mesh(
            &mut self,
            positions: &[[f32; 3]],
            sets: &[(usize, usize)],
        ) -> usize {
            let a = self.floats(
                "VEC3",
                &positions.iter().flatten().copied().collect::<Vec<_>>(),
            );
            let mut attributes = json!({"POSITION": a});
            for (n, &(joints, weights)) in sets.iter().enumerate() {
                attributes[format!("JOINTS_{n}")] = json!(joints);
                attributes[format!("WEIGHTS_{n}")] = json!(weights);
            }
            self.meshes
                .push(json!({"primitives": [{"attributes": attributes, "material": 0}]}));
            self.meshes.len() - 1
        }

        /// A triangle `p` as its own mesh with the first material; the mesh's index.
        pub(crate) fn triangle(&mut self, p: [[f32; 3]; 3]) -> usize {
            let a = self.floats("VEC3", &p.iter().flatten().copied().collect::<Vec<_>>());
            self.meshes
                .push(json!({"primitives": [{"attributes": {"POSITION": a}, "material": 0}]}));
            self.meshes.len() - 1
        }

        /// A node; its index. `fields` are the node's glTF properties (`mesh`, `translation`,
        /// `rotation`, `scale`, `matrix`, `children`).
        pub(crate) fn node(&mut self, fields: Value) -> usize {
            self.nodes.push(fields);
            self.nodes.len() - 1
        }

        /// Makes `child` a child of the node `parent`.
        pub(crate) fn child_of(&mut self, parent: usize, child: usize) {
            self.nodes[parent]["children"] = json!([child]);
        }

        /// An animation `name` with one channel: `node`'s `path` follows `values` from key time
        /// to key time, interpolated `interpolation` (`LINEAR`, `STEP` or `CUBICSPLINE`).
        pub(crate) fn animation(
            &mut self,
            name: &str,
            node: usize,
            path: &str,
            interpolation: &str,
            times: &[f32],
            values: &[f32],
        ) {
            self.animation_of(name, &[(node, path, interpolation, times, values)]);
        }

        /// An animation `name` with several channels, each as [`Self::animation`]'s one.
        pub(crate) fn animation_of(&mut self, name: &str, channels: &[Track]) {
            let (samplers, targets): (Vec<Value>, Vec<Value>) = channels
                .iter()
                .enumerate()
                .map(|(i, &(node, path, interpolation, times, values))| {
                    let t = self.floats("SCALAR", times);
                    let v = self.floats(if path == "rotation" { "VEC4" } else { "VEC3" }, values);
                    (
                        json!({"input": t, "interpolation": interpolation, "output": v}),
                        json!({"sampler": i, "target": {"node": node, "path": path}}),
                    )
                })
                .unzip();
            self.animations.push(json!({
                "name": name,
                "samplers": samplers,
                "channels": targets,
            }));
        }

        /// The GLB, `edit` applied to its JSON first.
        pub(crate) fn finish_json(self, edit: impl FnOnce(&mut Value)) -> Vec<u8> {
            let child: HashSet<usize> = self
                .nodes
                .iter()
                .flat_map(|n| n["children"].as_array().into_iter().flatten())
                .filter_map(|c| c.as_u64())
                .map(|c| c as usize)
                .collect();
            let roots: Vec<usize> = (0..self.nodes.len())
                .filter(|i| !child.contains(i))
                .collect();
            let mut doc = json!({
                "asset": {"version": "2.0"},
                "scene": 0,
                "scenes": [{"nodes": roots}],
                "nodes": self.nodes,
                "meshes": self.meshes,
                "materials": self.materials,
                "accessors": self.accessors,
                "bufferViews": self.views,
                "buffers": [{"byteLength": self.bin.len()}],
                "extensionsUsed": ["KHR_materials_emissive_strength"],
            });
            if !self.animations.is_empty() {
                doc["animations"] = Value::Array(self.animations);
            }
            if !self.skins.is_empty() {
                doc["skins"] = Value::Array(self.skins);
            }
            edit(&mut doc);
            pack(&doc, &self.bin)
        }

        /// The GLB.
        pub(crate) fn finish(self) -> Vec<u8> {
            self.finish_json(|_| {})
        }
    }

    /// The animation tells where the model's lowest point is at rest: what an imported object
    /// is raised by, the number the window's lift is made of.
    #[test]
    fn the_animation_records_the_lowest_rest_point() {
        let glb = parse(&hinge().finish()).unwrap();
        let low = playback::lowest_y(
            glb.rest_prims()
                .iter()
                .flat_map(|p| p.positions.iter())
                .map(|q| q[1]),
        );
        assert_eq!(glb.animation().rest_low_y, low);
        assert!(low.is_some(), "the hinge has a body");
    }

    /// A hinge: a body with a lid on it, a quarter turned in the file, that swings in one clip.
    pub(crate) fn hinge() -> Builder {
        let mut b = Builder::new("steel");
        let (body, lid) = (b.triangle(A), b.triangle(B));
        let n0 = b.node(json!({"mesh": body}));
        let n1 = b.node(json!({
            "mesh": lid, "translation": [1.0, 0.0, 0.0], "rotation": [0.0, 0.0, 0.3826834, 0.9238795],
        }));
        b.nodes[n0]["children"] = json!([n1]);
        b.animation(
            "swing",
            n1,
            "rotation",
            "LINEAR",
            &[0.0, 1.0],
            &[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, Q, Q],
        );
        b
    }

    /// The sine and the cosine of half a turn of `deg` degrees about Z: its quaternion.
    fn about_z(deg: f32) -> [f32; 4] {
        let half = deg.to_radians() / 2.0;
        [0.0, 0.0, half.sin(), half.cos()]
    }

    /// Rotation keys: each quaternion's four numbers in a row.
    fn turns(quats: &[[f32; 4]]) -> Vec<f32> {
        quats.iter().flatten().copied().collect()
    }

    /// No rotation.
    const SHUT: [f32; 4] = [0.0, 0.0, 0.0, 1.0];

    /// A chest in two levels of detail, for the tests of a catalogue asset's clips and pose
    /// (`model_animation`, `playback_tests`, `agents`): a body with a lid on it that opens
    /// upward. The first level (`chest_lod0`) is the authority: `open` swings the lid up (a
    /// quarter turn about Z in a second) and `shake` rattles it. The second level (`chest_lod1`)
    /// has the same `body` and `lid` nodes, a knob `lid2` of its own that its `open` moves too,
    /// no `shake`, and an `open` that takes twice as long.
    pub(crate) fn chest_lod0() -> Builder {
        let mut b = Builder::new("steel");
        let body = b.triangle(A);
        let lid = b.triangle(LID);
        let n0 = b.node(json!({"name": "body", "mesh": body}));
        let n1 = b.node(json!({"name": "lid", "mesh": lid, "translation": [0.0, 1.0, 0.0]}));
        b.nodes[n0]["children"] = json!([n1]);
        opens(&mut b, n1);
        rattles(&mut b, n1);
        b
    }

    /// The chest's second level of detail ([`chest_lod0`]).
    pub(crate) fn chest_lod1() -> Builder {
        let mut b = Builder::new("steel");
        let body = b.triangle(A);
        let lid = b.triangle(LID);
        let knob = b.triangle(KNOB);
        let n0 = b.node(json!({"name": "body", "mesh": body}));
        let n1 = b.node(json!({"name": "lid", "mesh": lid, "translation": [0.0, 1.0, 0.0]}));
        let n2 = b.node(json!({"name": "lid2", "mesh": knob, "translation": [0.0, 1.0, 0.1]}));
        b.nodes[n0]["children"] = json!([n1, n2]);
        b.animation_of(
            "open",
            &[
                (
                    n1,
                    "rotation",
                    "LINEAR",
                    &[0.0, 2.0],
                    &turns(&[SHUT, about_z(90.0)]),
                ),
                (
                    n2,
                    "translation",
                    "LINEAR",
                    &[0.0, 2.0],
                    &[0.0, 0.0, 0.0, 0.0, 0.5, 0.0],
                ),
            ],
        );
        b
    }

    const LID: [[f32; 3]; 3] = [[0.0, 0.0, 0.0], [0.8, 0.0, 0.0], [0.0, 0.15, 0.0]];
    const KNOB: [[f32; 3]; 3] = [[0.3, 0.0, 0.0], [0.5, 0.0, 0.0], [0.4, 0.15, 0.0]];

    /// The chest's `open` on `lid`: a quarter turn up about its hinge in a second.
    fn opens(b: &mut Builder, lid: usize) {
        b.animation(
            "open",
            lid,
            "rotation",
            "LINEAR",
            &[0.0, 1.0],
            &turns(&[SHUT, about_z(90.0)]),
        );
    }

    /// The chest's `shake` on `lid`: a second of rattling.
    fn rattles(b: &mut Builder, lid: usize) {
        b.animation(
            "shake",
            lid,
            "rotation",
            "LINEAR",
            &[0.0, 0.25, 0.5, 0.75, 1.0],
            &turns(&[
                SHUT,
                about_z(5.0),
                about_z(-5.0),
                about_z(5.0),
                about_z(-5.0),
            ]),
        );
    }

    /// The chest's second level of detail with its nodes as GameCraft's files have them: in
    /// another order than the first level's, and named with the level's suffix. `lid_LOD1` is
    /// node 0 and `body_LOD1` node 1, where the first level has no bone and its `lid`; and it
    /// has a knob of its own, `knob_LOD1`, that `open` slides. Its clips are the first level's
    /// ([`chest_lod0`]), so that the nodes are all a warning can be about.
    pub(crate) fn chest_lod1_named() -> Builder {
        let mut b = Builder::new("steel");
        let body = b.triangle(A);
        let lid = b.triangle(LID);
        let knob = b.triangle(KNOB);
        let n_lid =
            b.node(json!({"name": "lid_LOD1", "mesh": lid, "translation": [0.0, 1.0, 0.0]}));
        let n_body = b.node(json!({"name": "body_LOD1", "mesh": body}));
        let n_knob =
            b.node(json!({"name": "knob_LOD1", "mesh": knob, "translation": [0.0, 1.0, 0.1]}));
        b.nodes[n_body]["children"] = json!([n_lid, n_knob]);
        b.animation_of(
            "open",
            &[
                (
                    n_lid,
                    "rotation",
                    "LINEAR",
                    &[0.0, 1.0],
                    &turns(&[SHUT, about_z(90.0)]),
                ),
                (
                    n_knob,
                    "translation",
                    "LINEAR",
                    &[0.0, 1.0],
                    &[0.0, 0.0, 0.0, 0.5, 0.0, 0.0],
                ),
            ],
        );
        rattles(&mut b, n_lid);
        b
    }

    #[test]
    fn the_chest_levels_are_loaded_as_the_tests_expect() {
        let first = parse(&chest_lod0().finish()).unwrap();
        let second = parse(&chest_lod1().finish()).unwrap();
        fn lengths(c: &Clip) -> (&str, f32) {
            (c.name.as_str(), c.duration)
        }
        assert_eq!(
            first.clips.iter().map(lengths).collect::<Vec<_>>(),
            [("open", 1.0), ("shake", 1.0)]
        );
        assert_eq!(
            second.clips.iter().map(lengths).collect::<Vec<_>>(),
            [("open", 2.0)]
        );
        assert_eq!(first.parts.iter().map(|p| p.node).collect::<Vec<_>>(), [1]);
        assert_eq!(
            second.parts.iter().map(|p| p.node).collect::<Vec<_>>(),
            [1, 2]
        );
        // Both levels' bodies stand still and both lids hang at the same place.
        assert_eq!(first.prims, second.prims);
        assert_eq!(first.parts[0].rest, second.parts[0].rest);
        // `open` turns the lid a quarter about its hinge (0, 1, 0) in a second: its tip (0.8 m
        // along x) is then 0.8 m above the hinge, and half way it is at 45 degrees. Level 1's
        // takes twice as long: at 1 s it is where the first level is at 0.5 s.
        let mut sampler = keyframes::Sampler::default();
        let play = [keyframes::Played {
            clip: 0,
            start_s: 0.0,
            looped: false,
        }];
        let tip = |pose: &[f32; 16]| {
            Mat4::from_cols_array(pose).transform_point3(Vec3::new(0.8, 0.0, 0.0))
        };
        let rig = first.rig().unwrap();
        let up = tip(&sampler.pose(&rig, &play, 1.0)[0]);
        assert!(
            (up - Vec3::new(0.0, 1.8, 0.0)).length() < 1e-4,
            "the lid is up: {up:?}"
        );
        let half = tip(&sampler.pose(&rig, &play, 0.5)[0]);
        assert!(
            (half - Vec3::new(0.8 * Q, 1.0 + 0.8 * Q, 0.0)).length() < 1e-4,
            "half way: {half:?}"
        );
        let rig = second.rig().unwrap();
        let slow = tip(&sampler.pose(&rig, &play, 1.0)[0]);
        assert!(
            (slow - half).length() < 1e-4,
            "level 1's open takes 2 s: {slow:?}"
        );
    }

    /// A part's key is its name without the level's suffix: only a trailing `_LOD` with digits
    /// goes, case-sensitively; a node without a name has no key.
    #[test]
    fn a_part_s_key_is_its_name_without_the_level_suffix() {
        for (name, key) in [
            ("door_LOD2", Some("door")),
            ("door", Some("door")),
            ("door_LODx", Some("door_LODx")),
            ("door_LOD", Some("door_LOD")),
            ("door_LOD2_top", Some("door_LOD2_top")),
            ("door_lod1", Some("door_lod1")),
            ("Door_LOD1", Some("Door")),
            ("door_LOD01", Some("door")),
            ("a_LOD1_LOD2", Some("a_LOD1")),
            ("_LOD3", Some("")),
            ("", None),
        ] {
            assert_eq!(part_key(name), key, "{name:?}");
        }
    }

    fn nodes(xs: &[(usize, &str)]) -> Vec<(usize, String)> {
        xs.iter().map(|(n, name)| (*n, name.to_string())).collect()
    }

    /// The parts of a level are the first level's by name ([`part_key`]): in another order and
    /// with the level's suffix they are still found, and a name the first level lacks is not
    /// matched by index. Only where no name decides the index does: a node without a name on
    /// either side, a name that appears twice in a level (which is said, [`LevelMatch::twice`]).
    #[test]
    fn a_level_s_parts_are_the_first_level_s_by_name() {
        // Reordered and suffixed: the lid and the body are found, the knob is not in the first
        // level.
        let first = nodes(&[(1, "lid"), (3, "body")]);
        let level = nodes(&[(0, "lid_LOD1"), (1, "body_LOD1"), (2, "knob_LOD1")]);
        let m = match_level(&first, &level);
        assert_eq!(m.of_level, [Some(0), Some(1), None]);
        assert_eq!(m.of_first, [Some(0), Some(1)]);
        assert!(m.twice.is_empty());

        // The same index is not the same part.
        let none = LevelMatch {
            of_level: vec![None],
            of_first: vec![None],
            twice: Vec::new(),
        };
        assert_eq!(
            match_level(&nodes(&[(1, "lid")]), &nodes(&[(1, "knob")])),
            none
        );

        // A node without a name, on either side, is matched by index.
        let m = match_level(
            &nodes(&[(1, ""), (2, "lid")]),
            &nodes(&[(1, "body"), (2, "lid")]),
        );
        assert_eq!(m.of_level, [Some(0), Some(1)]);
        assert_eq!(m.of_first, [Some(0), Some(1)]);
        assert!(m.twice.is_empty());
        let m = match_level(&nodes(&[(1, "lid")]), &nodes(&[(1, ""), (3, "x")]));
        assert_eq!(m.of_level, [Some(0), None]);
        assert_eq!(m.of_first, [Some(0)]);
        // ... but not a part of the first level that a name gave to another.
        // The level's lid is node 2 here and the first level's part 0; its node 1 without a
        // name gets no part of the first level, as node 1 there is that lid.
        let m = match_level(
            &nodes(&[(1, "lid"), (2, "x")]),
            &nodes(&[(1, ""), (2, "lid")]),
        );
        assert_eq!(m.of_level, [None, Some(0)]);
        assert_eq!(m.of_first, [Some(1), None]);

        // A name that appears twice is matched by index, and said so.
        let m = match_level(
            &nodes(&[(3, "door"), (5, "door"), (7, "lid")]),
            &nodes(&[(3, "door"), (7, "lid")]),
        );
        assert_eq!(m.of_level, [Some(0), Some(2)]);
        assert_eq!(m.of_first, [Some(0), None, Some(1)]);
        assert_eq!(m.twice, [("door".to_string(), 1, 2)]);
        let m = match_level(
            &nodes(&[(3, "door")]),
            &nodes(&[(3, "door"), (5, "door_LOD1")]),
        );
        assert_eq!(m.of_level, [Some(0), None]);
        assert_eq!(m.of_first, [Some(0)]);
        assert_eq!(m.twice, [("door".to_string(), 2, 1)]);
        // Twice in a level the other level has no such name in: nothing is ambiguous.
        let m = match_level(&nodes(&[(1, "lid")]), &nodes(&[(3, "door"), (5, "door")]));
        assert_eq!(m.of_level, [None, None]);
        assert!(m.twice.is_empty());
    }

    /// The chest's second level with its nodes reordered and suffixed ([`chest_lod1_named`])
    /// loads as the others do, with the first level's clips; its lid is the first level's lid
    /// by name, its knob is its own.
    #[test]
    fn the_named_level_is_loaded_as_the_tests_expect() {
        let first = parse(&chest_lod0().finish()).unwrap();
        let third = parse(&chest_lod1_named().finish()).unwrap();
        fn lengths(c: &Clip) -> (&str, f32) {
            (c.name.as_str(), c.duration)
        }
        assert_eq!(
            third.clips.iter().map(lengths).collect::<Vec<_>>(),
            first.clips.iter().map(lengths).collect::<Vec<_>>(),
            "the same clips as the first level"
        );
        assert_eq!(
            third.nodes(),
            [(0, "lid_LOD1".to_string()), (2, "knob_LOD1".to_string())]
        );
        // Both bodies stand still and both lids hang at the same place.
        assert_eq!(first.prims, third.prims);
        assert_eq!(first.parts[0].rest, third.parts[0].rest);
        let m = match_level(&first.nodes(), &third.nodes());
        assert_eq!(
            m.of_level,
            [Some(0), None],
            "the lid by name, the knob its own"
        );
        assert_eq!(m.of_first, [Some(0)]);
        assert!(m.twice.is_empty());
    }

    #[test]
    fn a_hinge_is_one_part_with_its_clip() {
        let g = parse(&hinge().finish()).unwrap();
        // The body is the static model; the lid is kept apart, in its own space.
        assert_eq!(g.prims, vec![as_is(A)]);
        assert_eq!(
            g.parts,
            vec![AnimatedPart {
                node: 1,
                name: String::new(),
                prims: vec![as_is(B)],
                rest: Trs {
                    translation: [1.0, 0.0, 0.0],
                    rotation: [0.0, 0.0, 0.3826834, 0.9238795],
                    scale: [1.0; 3],
                },
                parent: None,
            }]
        );
        assert_eq!(
            g.clips,
            vec![Clip {
                name: "swing".into(),
                duration: 1.0,
                channels: vec![Channel {
                    node: 0,
                    path: Path::Rotation,
                    interpolation: Interpolation::Linear,
                    times: vec![0.0, 1.0],
                    values: vec![0.0, 0.0, 0.0, 1.0, 0.0, 0.0, Q, Q],
                }],
            }]
        );
    }

    #[test]
    fn an_empty_node_moves_the_mesh_under_it() {
        let mut b = Builder::new("steel");
        let m = b.triangle(A);
        let empty = b.node(json!({"translation": [0.0, 2.0, 0.0]}));
        let child = b.node(json!({"mesh": m, "translation": [1.0, 0.0, 0.0]}));
        b.nodes[empty]["children"] = json!([child]);
        b.animation(
            "turn",
            empty,
            "rotation",
            "STEP",
            &[0.0, 0.5],
            &[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, Q, Q],
        );
        let g = parse(&b.finish()).unwrap();
        assert!(g.prims.is_empty(), "nothing of it stands still");
        assert_eq!(g.parts.len(), 1);
        // The mesh where the child has it, relative to the node that moves.
        assert_eq!(
            g.parts[0].prims,
            vec![Prim {
                positions: vec![[1.0, 0.0, 0.0], [2.0, 0.0, 0.0], [1.0, 1.0, 0.0]],
                ..as_is(A)
            }]
        );
        assert_eq!(
            g.parts[0].rest,
            Trs {
                translation: [0.0, 2.0, 0.0],
                ..Trs::IDENTITY
            }
        );
        assert_eq!(g.parts[0].parent, None);
        assert_eq!(g.clips[0].channels[0].interpolation, Interpolation::Step);
        assert_eq!(g.clips[0].duration, 0.5);
        // At rest the whole model stands where the file has it: 1 m east, 2 m up.
        let whole = g.rest_prims();
        assert_eq!(whole.len(), 1);
        let got = whole[0].positions[0];
        assert!(
            (got[0] - 1.0).abs() < 1e-5 && (got[1] - 2.0).abs() < 1e-5 && got[2].abs() < 1e-5,
            "{got:?}"
        );
    }

    #[test]
    fn a_fixed_node_between_the_root_and_a_moving_one_is_kept_too() {
        // A chest turned and set down 5 m east, with a lid 1 m up that opens. Without the chest
        // in the chain the lid would swing round the model's origin.
        let mut b = Builder::new("steel");
        let (chest, lid) = (b.triangle(A), b.triangle(B));
        let n0 = b.node(json!({
            "mesh": chest, "translation": [5.0, 0.0, 0.0], "rotation": [0.0, Q, 0.0, Q],
        }));
        let n1 = b.node(json!({"mesh": lid, "translation": [0.0, 1.0, 0.0]}));
        b.nodes[n0]["children"] = json!([n1]);
        b.animation(
            "open",
            n1,
            "rotation",
            "LINEAR",
            &[0.0, 2.0],
            &[0.0, 0.0, 0.0, 1.0, 0.0, Q, 0.0, Q],
        );
        let bytes = b.finish();
        let g = parse(&bytes).unwrap();
        assert!(g.prims.is_empty() && g.parts.len() == 2);
        assert_eq!((g.parts[0].parent, g.parts[1].parent), (None, Some(0)));
        assert_eq!(g.parts[0].rest.translation, [5.0, 0.0, 0.0]);
        assert_eq!(g.parts[1].rest.translation, [0.0, 1.0, 0.0]);
        assert_eq!(g.parts[1].prims, vec![as_is(B)]);
        assert_eq!(g.clips[0].channels[0].node, 1);
        // At rest it is the model the flat loader draws.
        let flat = flat_parse(&bytes).unwrap();
        let rest = g.rest_prims();
        assert_eq!(rest.len(), flat.prims.len());
        for (mine, theirs) in rest.iter().zip(&flat.prims) {
            assert_eq!(mine.material, theirs.material);
            assert_eq!(mine.indices, theirs.indices);
            assert_eq!(mine.positions.len(), theirs.positions.len());
            for (a, b) in mine
                .positions
                .iter()
                .chain(&mine.normals)
                .zip(theirs.positions.iter().chain(&theirs.normals))
            {
                assert!(
                    a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-5),
                    "{a:?} vs {b:?}"
                );
            }
        }
    }

    #[test]
    fn a_static_model_loads_as_before() {
        // Three deep with a mirror in the chain and two materials, and a second root: nothing
        // an animation touches.
        let mut b = Builder::new("lamp_emitter");
        b.materials.push(json!({"name": "Window_Glass"}));
        let (a, c, d) = (b.triangle(A), b.triangle(B), b.triangle(C));
        b.meshes[d]["primitives"][0]["material"] = json!(1);
        let n0 = b.node(json!({"mesh": a, "scale": [2.0, 2.0, 2.0]}));
        let n1 = b
            .node(json!({"mesh": c, "rotation": [0.0, Q, 0.0, Q], "translation": [0.0, 1.0, 0.0]}));
        let n2 = b.node(json!({"mesh": d, "scale": [-1.0, 1.0, 1.0]}));
        b.nodes[n0]["children"] = json!([n1]);
        b.nodes[n1]["children"] = json!([n2]);
        b.node(json!({"mesh": a, "translation": [0.0, 0.0, 3.0]}));
        for bytes in [
            glb([0.0, 2.0, 0.0], "lamp_emitter"),
            glb([0.0; 3], "Window_Glass"),
            b.finish(),
        ] {
            let g = parse(&bytes).unwrap();
            assert!(g.parts.is_empty() && g.clips.is_empty(), "nothing moves");
            assert_eq!(g, flat_parse(&bytes).unwrap(), "the same model as before");
            assert_eq!(g.rest_prims().as_ref(), g.prims.as_slice());
        }
    }

    #[test]
    fn cubic_keys_and_quantised_rotations_are_read() {
        let mut b = Builder::new("steel");
        let m = b.triangle(A);
        let n0 = b.node(json!({"mesh": m}));
        let t = b.floats("SCALAR", &[0.0, 2.0]);
        // A tangent of 1 m/s out of the first key, none into the second.
        let v = b.floats(
            "VEC3",
            &[
                0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 4.0, 0.0, 0.0, 0.0,
                0.0, 0.0,
            ],
        );
        // Two rotations as snorm16: none, then a quarter turn about Y (32767 * sin 45 degrees).
        let r = b.shorts("VEC4", &[0, 0, 0, 32767, 0, 0, 23170, 23170]);
        b.animations.push(json!({
            "name": "slide",
            "samplers": [
                {"input": t, "interpolation": "CUBICSPLINE", "output": v},
                {"input": t, "interpolation": "LINEAR", "output": r},
            ],
            "channels": [
                {"sampler": 0, "target": {"node": n0, "path": "translation"}},
                {"sampler": 1, "target": {"node": n0, "path": "rotation"}},
            ],
        }));
        let g = parse(&b.finish()).unwrap();
        let clip = &g.clips[0];
        assert_eq!((clip.name.as_str(), clip.duration), ("slide", 2.0));
        assert_eq!(
            clip.channels[0],
            Channel {
                node: 0,
                path: Path::Translation,
                interpolation: Interpolation::CubicSpline,
                times: vec![0.0, 2.0],
                values: vec![
                    0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 4.0, 0.0, 0.0, 0.0,
                    0.0, 0.0,
                ],
            }
        );
        assert_eq!(clip.channels[1].path, Path::Rotation);
        let rotations = [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, Q, Q];
        for (got, want) in clip.channels[1].values.iter().zip(rotations) {
            assert!((got - want).abs() < 1e-4, "{got}");
        }
        // Half way: the spline leaves its first key along the tangent, 0.125 * 1 m/s * 2 s =
        // 0.25 m, on its way to 4 m.
        let at = keyframes::sample(clip, 1.0, false, &[g.parts[0].rest])[0].translation;
        assert!((at[0] - 2.25).abs() < 1e-4 && at[1].abs() < 1e-5, "{at:?}");
    }

    /// A triangle with its normals, as comparable bits of rounded floats.
    type Triangle = (usize, [[u32; 3]; 3], [[u32; 3]; 3]);

    /// The triangles of `prims` whatever order they were merged in: per material, each triangle
    /// turned to start at its least vertex (so its winding stays), with its normals, rounded to
    /// a tenth of a millimetre, sorted.
    fn oriented(prims: &[Prim]) -> Vec<Triangle> {
        // A tenth of a millimetre, as bits (and no negative zero: the two loaders round it
        // either way).
        let round = |c: f32| {
            let r = (c * 10_000.0).round() / 10_000.0;
            (if r == 0.0 { 0.0 } else { r }).to_bits()
        };
        let mut out = Vec::new();
        for p in prims {
            for t in p.indices.as_chunks::<3>().0 {
                let v: [[f32; 3]; 3] = std::array::from_fn(|k| p.positions[t[k] as usize]);
                let n: [[f32; 3]; 3] = std::array::from_fn(|k| p.normals[t[k] as usize]);
                let (rv, rn) = (v.map(|q| q.map(round)), n.map(|q| q.map(round)));
                let first = (0..3).min_by_key(|k| rv[*k]).expect("three corners");
                let turn = |a: [[u32; 3]; 3]| std::array::from_fn(|k| a[(first + k) % 3]);
                out.push((p.material, turn(rv), turn(rn)));
            }
        }
        out.sort();
        out
    }

    /// A model that moves: its triangles at rest are the flat loader's, the same way round.
    fn rest_is_flat(bytes: &[u8]) {
        let g = parse(bytes).unwrap();
        assert!(
            !g.parts.is_empty() && !g.clips.is_empty(),
            "something moves"
        );
        let flat = flat_parse(bytes).unwrap();
        assert_eq!(g.materials, flat.materials);
        let rest = g.rest_prims();
        assert_eq!(oriented(&rest), oriented(&flat.prims));
        assert_eq!(
            g.rig()
                .map(|r| (r.rest.len(), r.parents.len(), r.clips.len())),
            Some((g.parts.len(), g.parts.len(), g.clips.len()))
        );
    }

    #[test]
    fn a_mirrored_part_and_a_mirrored_node_under_it_draw_as_the_flat_loader() {
        // The body stands; the lid is mirrored (its node scales x by -1) and swings; under the
        // lid a fixed node mirrored again carries a third triangle.
        let mut b = Builder::new("steel");
        let (body, lid, tag) = (b.triangle(A), b.triangle(B), b.triangle(C));
        let n0 = b.node(json!({"mesh": body}));
        let n1 = b.node(json!({
            "mesh": lid, "scale": [-1.0, 1.0, 1.0], "translation": [1.0, 0.0, 0.0],
        }));
        let n2 = b.node(json!({
            "mesh": tag, "scale": [-1.0, 1.0, 1.0], "translation": [0.0, 1.0, 0.0],
        }));
        b.nodes[n0]["children"] = json!([n1]);
        b.nodes[n1]["children"] = json!([n2]);
        b.animation(
            "swing",
            n1,
            "rotation",
            "LINEAR",
            &[0.0, 1.0],
            &[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, Q, Q],
        );
        let bytes = b.finish();
        let g = parse(&bytes).unwrap();
        assert_eq!(g.prims, vec![as_is(A)]);
        assert_eq!(g.parts.len(), 1);
        assert!(
            g.animation_warnings.is_empty(),
            "{:?}",
            g.animation_warnings
        );
        // The part's rest carries the mirror, so its own triangle is not mirrored; the tag under
        // it lies as its node has it relative to the lid (mirrored again, 1 m up).
        assert_eq!(g.parts[0].prims.len(), 1, "one material");
        assert_eq!(
            g.parts[0].prims[0].positions,
            [
                B[0],
                B[1],
                B[2],
                [0.0, 1.0, 1.0],
                [0.0, 2.0, 1.0],
                [-1.0, 1.0, 1.0]
            ]
        );
        assert_eq!(
            g.parts[0].rest,
            Trs {
                translation: [1.0, 0.0, 0.0],
                rotation: [0.0, 0.0, 0.0, 1.0],
                scale: [-1.0, 1.0, 1.0],
            }
        );
        rest_is_flat(&bytes);
    }

    #[test]
    fn a_chain_keeps_its_moved_ends_and_skips_an_identity_node_between() {
        // P (a chest, moved) has I under it (the identity, with a triangle of its own), and I
        // has M under it (a lid, moved). The file lists M first: P is the part after its child.
        let mut b = Builder::new("steel");
        let (a, c, bb) = (b.triangle(A), b.triangle(C), b.triangle(B));
        let m = b.node(json!({"mesh": bb, "translation": [1.0, 0.0, 0.0]}));
        let i = b.node(json!({"mesh": c}));
        let p = b.node(json!({
            "mesh": a, "translation": [0.0, 1.0, 0.0], "rotation": [0.0, Q, 0.0, Q],
        }));
        b.nodes[p]["children"] = json!([i]);
        b.nodes[i]["children"] = json!([m]);
        b.animation(
            "lift",
            p,
            "translation",
            "LINEAR",
            &[0.0, 1.0],
            &[0.0, 1.0, 0.0, 0.0, 3.0, 0.0],
        );
        b.animation(
            "open",
            m,
            "rotation",
            "LINEAR",
            &[0.0, 1.0],
            &[0.0, 0.0, 0.0, 1.0, 0.0, Q, 0.0, Q],
        );
        let bytes = b.finish();
        let g = parse(&bytes).unwrap();
        assert!(
            g.prims.is_empty(),
            "the chest and what is under it move with it"
        );
        assert_eq!(
            g.parts.len(),
            2,
            "M and P; I is the identity and adds nothing"
        );
        assert_eq!(
            (g.parts[0].rest.translation, g.parts[1].rest.translation),
            ([1.0, 0.0, 0.0], [0.0, 1.0, 0.0])
        );
        assert_eq!(
            g.parts[0].parent,
            Some(1),
            "M hangs under P, the part after it"
        );
        assert_eq!(g.parts[1].parent, None);
        // I's triangle belongs to P, where it lies relative to P (one material: one prim).
        assert_eq!(g.parts[1].prims.len(), 1);
        assert_eq!(
            g.parts[1].prims[0].positions,
            [A[0], A[1], A[2], C[0], C[1], C[2]]
        );
        assert_eq!(g.parts[1].prims[0].indices, vec![0, 1, 2, 3, 4, 5]);
        assert_eq!(g.parts[0].prims, vec![as_is(B)]);
        assert_eq!(
            (g.clips[0].name.as_str(), g.clips[0].channels[0].node),
            ("lift", 1)
        );
        assert_eq!(
            (g.clips[1].name.as_str(), g.clips[1].channels[0].node),
            ("open", 0)
        );
        rest_is_flat(&bytes);
        // The rig poses with a parent after its child: half open, only the lid's matrix differs
        // from its rest.
        let rig = g.rig().unwrap();
        let rest = keyframes::model_space(&rig.parents, &rig.rest);
        let pose = |clip: usize, t: f32| {
            keyframes::model_space(
                &rig.parents,
                &keyframes::sample(&rig.clips[clip], t, false, &rig.rest),
            )
        };
        let half = pose(1, 0.5);
        assert_eq!(half[1], rest[1]);
        assert_ne!(half[0], rest[0]);
        // A quarter of the way into the lift (1 to 3 m in a second), the chest is 0.5 m higher,
        // the lid with it.
        let pose = pose(0, 0.25);
        assert!(
            (pose[1][13] - rest[1][13] - 0.5).abs() < 1e-5,
            "{}",
            pose[1][13]
        );
        assert!(
            (pose[0][13] - rest[0][13] - 0.5).abs() < 1e-5,
            "{}",
            pose[0][13]
        );
    }

    /// What `parse` says of a file it refuses; it must not panic on any of them.
    fn refused(bytes: &[u8]) -> String {
        std::panic::catch_unwind(|| parse(bytes))
            .expect("no panic")
            .expect_err("the file is refused")
    }

    /// The one-triangle model with a translation channel over two keys, `edit` on its JSON:
    /// accessor 1 holds the key times over buffer view 1, accessor 2 the values over view 2.
    fn bad_animation(edit: impl FnOnce(&mut Value)) -> Vec<u8> {
        let mut b = Builder::new("steel");
        let m = b.triangle(A);
        let n0 = b.node(json!({"mesh": m}));
        b.animation(
            "x",
            n0,
            "translation",
            "LINEAR",
            &[0.0, 1.0],
            &[1.0, 0.0, 0.0, 2.0, 0.0, 0.0],
        );
        b.finish_json(edit)
    }

    #[test]
    fn a_bad_animation_is_dropped_not_the_model() {
        type Edit = Box<dyn FnOnce(&mut Value)>;
        let cases: Vec<(&str, Edit, &str)> = vec![
            (
                "a node that does not exist",
                Box::new(|j| j["animations"][0]["channels"][0]["target"]["node"] = json!(7)),
                "does not exist",
            ),
            (
                "one value for two keys",
                Box::new(|j| j["accessors"][2]["count"] = json!(1)),
                "keys",
            ),
            (
                "an empty accessor",
                Box::new(|j| j["accessors"][1]["count"] = json!(0)),
                "empty",
            ),
            (
                "keys beyond their buffer view",
                Box::new(|j| j["accessors"][1]["count"] = json!(5)),
                "buffer view",
            ),
            (
                "times that are not floats",
                Box::new(|j| j["accessors"][1]["componentType"] = json!(5123)),
                "key times",
            ),
            (
                "times with a width",
                Box::new(|j| j["accessors"][1]["type"] = json!("VEC2")),
                "key times",
            ),
            (
                "a stride under the element",
                Box::new(|j| j["bufferViews"][2]["byteStride"] = json!(4)),
                "byteStride",
            ),
            (
                "values with the wrong width",
                Box::new(|j| j["accessors"][2]["type"] = json!("VEC4")),
                "values",
            ),
            (
                "a buffer outside the file",
                Box::new(|j| {
                    j["buffers"]
                        .as_array_mut()
                        .unwrap()
                        .push(json!({"uri": "keys.bin", "byteLength": 8}));
                    for v in [1, 2] {
                        j["bufferViews"][v]["buffer"] = json!(1);
                    }
                }),
                "embedded",
            ),
            (
                "a quantised integer translation (KHR_mesh_quantization)",
                Box::new(|j| {
                    j["accessors"][2]["componentType"] = json!(5123);
                    j["accessors"][2]["normalized"] = json!(false);
                    j["extensionsUsed"]
                        .as_array_mut()
                        .unwrap()
                        .push(json!("KHR_mesh_quantization"));
                }),
                "not floats",
            ),
        ];
        for (what, edit, word) in cases {
            let bytes = bad_animation(edit);
            let flat = flat_parse(&bytes).unwrap();
            let g = parse(&bytes).unwrap_or_else(|e| panic!("{what}: the model is refused: {e}"));
            assert_eq!(g.prims, flat.prims, "{what}: drawn as before");
            assert!(g.parts.is_empty() && g.clips.is_empty(), "{what}");
            // The channel says why it went, then the animation it was all of.
            assert_eq!(
                g.animation_warnings.len(),
                2,
                "{what}: {:?}",
                g.animation_warnings
            );
            assert!(
                g.animation_warnings[0].contains(word),
                "{what}: {:?}",
                g.animation_warnings
            );
            assert!(g.animation_warnings[1].contains("left out"), "{what}");
            assert_eq!(g.rest_prims().as_ref(), g.prims.as_slice(), "{what}");
        }
        let one = |times: &[f32], values: &[f32], interpolation: &str| -> Vec<u8> {
            let mut b = Builder::new("steel");
            let m = b.triangle(A);
            let n0 = b.node(json!({"mesh": m}));
            b.animation("x", n0, "translation", interpolation, times, values);
            b.finish()
        };
        for (times, values, interpolation, word) in [
            (
                &[0.0, f32::NAN][..],
                &[1.0, 0.0, 0.0, 2.0, 0.0, 0.0][..],
                "LINEAR",
                "finite",
            ),
            (
                &[0.0, 1.0][..],
                &[f32::INFINITY, 0.0, 0.0, 2.0, 0.0, 0.0][..],
                "LINEAR",
                "finite",
            ),
            (&[-0.5, 1.0][..], &[1.0; 6][..], "LINEAR", "negative"),
            (&[1.0, 1.0][..], &[1.0; 6][..], "LINEAR", "ascending"),
            (&[0.0][..], &[0.0; 9][..], "CUBICSPLINE", "two keys"),
        ] {
            let bytes = one(times, values, interpolation);
            let g = parse(&bytes)
                .unwrap_or_else(|e| panic!("{interpolation} {times:?}: the model is refused: {e}"));
            assert!(
                g.clips.is_empty() && g.parts.is_empty(),
                "{interpolation} {times:?}"
            );
            let w = &g.animation_warnings;
            assert_eq!(w.len(), 2, "the channel, then the animation: {w:?}");
            assert!(w[0].contains(word), "{w:?}");
            assert!(w[1].contains("left out"), "{w:?}");
            assert_eq!(g.prims, flat_parse(&bytes).unwrap().prims);
        }
        // A rotation that is all zero, and a value beyond what a float animation may hold.
        let mut b = Builder::new("steel");
        let m = b.triangle(A);
        let n0 = b.node(json!({"mesh": m}));
        b.animation("spin", n0, "rotation", "LINEAR", &[0.0, 1.0], &[0.0; 8]);
        let g = parse(&b.finish()).unwrap();
        assert!(g.clips.is_empty() && g.animation_warnings[0].contains("zero"));
        let g = parse(&one(
            &[0.0, 1.0],
            &[1e30, 0.0, 0.0, 0.0, 0.0, 0.0],
            "LINEAR",
        ))
        .unwrap();
        assert!(
            g.animation_warnings[0].contains("1e6"),
            "{:?}",
            g.animation_warnings
        );
        // Still refused, as broken geometry is: a file that is not a GLB (a sampler that does
        // not exist fails the crate's own check), and a hierarchy that loops back on itself.
        let bytes = bad_animation(|j| j["animations"][0]["channels"][0]["sampler"] = json!(3));
        assert!(refused(&bytes).contains("GLB"));
        let mut b = Builder::new("steel");
        let m = b.triangle(A);
        let n0 = b.node(json!({"mesh": m}));
        let n1 = b.node(json!({}));
        let root = b.node(json!({}));
        b.nodes[n0]["children"] = json!([n1]);
        b.nodes[n1]["children"] = json!([n0]);
        b.nodes[root]["children"] = json!([n0]);
        assert!(refused(&b.finish()).contains("loops"));
    }

    #[test]
    fn a_clip_keeps_its_good_channels_and_loses_the_bad_ones() {
        // A hinge whose swing has a good rotation, a translation with one key time missing and
        // a scale that is all beyond the limits.
        let mut b = hinge();
        let t = b.floats("SCALAR", &[0.0, 1.0]);
        let short = b.floats("VEC3", &[0.0, 0.0, 0.0]);
        let big = b.floats("VEC3", &[2.0, 2.0, 2.0, 1e7, 1.0, 1.0]);
        b.animations[0]["samplers"].as_array_mut().unwrap().extend([
            json!({"input": t, "interpolation": "LINEAR", "output": short}),
            json!({"input": t, "interpolation": "LINEAR", "output": big}),
        ]);
        b.animations[0]["channels"].as_array_mut().unwrap().extend([
            json!({"sampler": 1, "target": {"node": b.nodes.len() - 1, "path": "translation"}}),
            json!({"sampler": 2, "target": {"node": b.nodes.len() - 1, "path": "scale"}}),
        ]);
        let g = parse(&b.finish()).unwrap();
        assert_eq!(g.parts.len(), 1);
        assert_eq!(g.clips.len(), 1, "the clip stays");
        assert_eq!(g.clips[0].channels.len(), 1, "with its rotation");
        assert_eq!(g.clips[0].channels[0].path, Path::Rotation);
        assert_eq!(g.animation_warnings.len(), 2, "{:?}", g.animation_warnings);
        assert!(
            g.animation_warnings[0].contains("keys") && g.animation_warnings[1].contains("1e6"),
            "{:?}",
            g.animation_warnings
        );
    }

    // ---- skins ----

    /// A translation, column-major.
    fn translation(x: f32, y: f32, z: f32) -> Matrix {
        let mut m = [
            1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
        ];
        m[12..15].copy_from_slice(&[x, y, z]);
        m
    }

    /// The bar's triangles, in bind space: two quads of 1 m by 25 cm along x, the seam at x = 1.
    const BAR: [[f32; 3]; 12] = [
        [0.0, 0.0, 0.0],
        [1.0, 0.0, 0.0],
        [1.0, 0.25, 0.0],
        [0.0, 0.0, 0.0],
        [1.0, 0.25, 0.0],
        [0.0, 0.25, 0.0],
        [1.0, 0.0, 0.0],
        [2.0, 0.0, 0.0],
        [2.0, 0.25, 0.0],
        [1.0, 0.0, 0.0],
        [2.0, 0.25, 0.0],
        [1.0, 0.25, 0.0],
    ];

    /// How each vertex of the bar is bound: the near half (x < 1) on joint 0, the seam (x = 1)
    /// half by half, the far half (x > 1) on joint 1.
    fn bar_binding(p: [f32; 3]) -> ([u16; 4], [f32; 4]) {
        if p[0] < 1.0 {
            ([0, 0, 0, 0], [1.0, 0.0, 0.0, 0.0])
        } else if p[0] == 1.0 {
            ([0, 1, 0, 0], [0.5, 0.5, 0.0, 0.0])
        } else {
            ([1, 0, 0, 0], [1.0, 0.0, 0.0, 0.0])
        }
    }

    fn flat16(v: &[[u16; 4]]) -> Vec<u16> {
        v.iter().flatten().copied().collect()
    }

    fn flatf(v: &[[f32; 4]]) -> Vec<f32> {
        v.iter().flatten().copied().collect()
    }

    /// A bar of two joints for the skin tests, its joints and weights written by `make_joints`
    /// and `make_weights`: 2 m long, 25 cm tall, lying along x a metre above the ground. `base`
    /// (node 0) is at (0, 1, 0), `tip` (node 1) is 1 m along x under it, and the mesh `bar`
    /// (node 2) hangs under the base in bind space, its vertices from the origin. The near half
    /// hangs on the base, the far half on the tip, the seam half by half; bound as a file binds
    /// a mesh under its node, so that at rest every vertex is where the file has it (the base's
    /// frame is the bar's, the tip's is 1 m along x: `inverse_bind` takes the bar's frame into
    /// the joint's). One clip, `bend`, turns the tip a quarter about Z in a second: the far
    /// half then points up from the seam.
    pub(crate) fn bar_bound(
        make_joints: impl Fn(&mut Builder, &[u16]) -> usize,
        make_weights: impl Fn(&mut Builder, &[f32]) -> usize,
    ) -> Builder {
        let (joints, weights): (Vec<[u16; 4]>, Vec<[f32; 4]>) =
            BAR.iter().map(|&p| bar_binding(p)).unzip();
        let mut b = Builder::new("steel");
        let j = make_joints(&mut b, &flat16(&joints));
        let w = make_weights(&mut b, &flatf(&weights));
        let mesh = b.skinned_mesh(&BAR, &[(j, w)]);
        let base = b.node(json!({"name": "base", "translation": [0.0, 1.0, 0.0]}));
        let tip = b.node(json!({"name": "tip", "translation": [1.0, 0.0, 0.0]}));
        let bar = b.node(json!({"name": "bar", "mesh": mesh, "skin": 0}));
        b.nodes[base]["children"] = json!([tip, bar]);
        b.skin(
            "skeleton",
            &[base, tip],
            Some(&[translation(0.0, 0.0, 0.0), translation(-1.0, 0.0, 0.0)]),
        );
        b.animation(
            "bend",
            tip,
            "rotation",
            "LINEAR",
            &[0.0, 1.0],
            &[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, Q, Q],
        );
        b
    }

    /// The bar with its joints as unsigned shorts and its weights as floats.
    pub(crate) fn bar() -> Builder {
        bar_bound(
            |b, v| b.ushorts("VEC4", false, v),
            |b, v| b.floats("VEC4", v),
        )
    }

    /// The loaded bar with its skin and its mesh.
    struct LoadedBar {
        g: Glb,
    }

    impl LoadedBar {
        fn load(bytes: &[u8]) -> Self {
            Self {
                g: parse(bytes).unwrap(),
            }
        }
        fn skin(&self) -> &Skin {
            &self.g.skins[0]
        }
        fn mesh(&self) -> &SkinnedMesh {
            &self.g.skins[0].meshes[0]
        }
        fn prim(&self) -> &SkinnedPrim {
            &self.g.skins[0].meshes[0].prims[0]
        }
    }

    /// A skinned bar loads with its joints as the rig (nodes without geometry), its mesh in bind
    /// space under its node, and nothing of it as a rigid part.
    #[test]
    fn a_skinned_bar_is_read_in_bind_space_with_its_joints_in_the_rig() {
        let bytes = bar().finish();
        let b = LoadedBar::load(&bytes);
        let g = &b.g;
        assert!(g.prims.is_empty(), "nothing of it stands still");
        assert_eq!(b.skin().name, "skeleton");
        assert_eq!(g.skins.len(), 1);
        // The joints are the rig: the base, the tip under it; neither has triangles.
        assert_eq!(g.parts.iter().map(|p| p.node).collect::<Vec<_>>(), [0, 1]);
        assert!(g.parts.iter().all(|p| p.prims.is_empty()));
        assert_eq!((g.parts[0].parent, g.parts[1].parent), (None, Some(0)));
        assert_eq!(g.parts[0].rest.translation, [0.0, 1.0, 0.0]);
        assert_eq!(g.parts[1].rest.translation, [1.0, 0.0, 0.0]);
        assert_eq!(g.nodes(), [(0, "base".to_string()), (1, "tip".to_string())]);
        // The clip turns the tip.
        assert_eq!(g.clips.len(), 1);
        assert_eq!(
            (g.clips[0].name.as_str(), g.clips[0].channels[0].node),
            ("bend", 1)
        );
        let skin = b.skin();
        assert_eq!(skin.joints, [0, 1], "the joints name parts");
        assert_eq!(skin.influences_max, 2, "the seam is shared by two joints");
        assert_eq!(
            skin.inverse_bind,
            [translation(0.0, 0.0, 0.0), translation(-1.0, 0.0, 0.0)]
        );
        assert_eq!(skin.meshes.len(), 1);
        let mesh = b.mesh();
        assert_eq!((mesh.node, mesh.name.as_str()), (2, "bar"));
        assert_eq!(mesh.space, translation(0.0, 1.0, 0.0), "under the base");
        assert_eq!(mesh.space_inverse, translation(0.0, -1.0, 0.0));
        // In bind space: from the origin, as the file has the vertices.
        let prim = b.prim();
        assert_eq!(prim.material, 0);
        assert_eq!(prim.positions, BAR.to_vec());
        assert_eq!(prim.indices, (0..12).collect::<Vec<u32>>());
        assert_eq!(prim.normals[0], [0.0, 0.0, 1.0], "computed, facing +Z");
        let (joints, weights): (Vec<[u16; 4]>, Vec<[f32; 4]>) =
            BAR.iter().map(|&p| bar_binding(p)).unzip();
        assert_eq!(prim.joints, joints);
        assert_eq!(prim.weights, weights);
        assert!(
            g.animation_warnings.is_empty(),
            "{:?}",
            g.animation_warnings
        );
        // The animation tells of the skin and names the bones.
        let a = g.animation();
        assert_eq!(
            a.skin,
            Some(playback::SkinInfo {
                joints: 2,
                influences_max: 2
            })
        );
        assert_eq!(a.nodes, g.nodes());
        assert_eq!(
            a.rig.as_ref().map(|r| (r.rest.len(), r.parents.clone())),
            Some((2, vec![None, Some(0)]))
        );
        // At rest the bar is where the file has it: a metre up, and as the flat loader draws it.
        let rest = g.rest_prims();
        assert_eq!(rest.len(), 1);
        let ys: Vec<f32> = rest[0].positions.iter().map(|p| p[1]).collect();
        assert_eq!(
            ys,
            [
                1.0, 1.0, 1.25, 1.0, 1.25, 1.25, 1.0, 1.0, 1.25, 1.0, 1.25, 1.25
            ]
        );
        assert!(rest[0].positions.iter().all(|p| p[2] == 0.0));
        rest_is_flat(&bytes);
    }

    /// Joints are read as unsigned bytes or unsigned shorts, weights as floats or as normalised
    /// bytes or shorts: the same binding, within the rounding of the file's precision.
    #[test]
    fn joints_are_bytes_or_shorts_and_weights_floats_or_normalised_integers() {
        let reference = LoadedBar::load(&bar().finish());
        let want = &reference.prim().weights;
        let scaled = |v: &[f32], to: f32| -> Vec<u16> {
            v.iter().map(|x| (x * to).round() as u16).collect()
        };
        let as_bytes = |v: &[u16]| -> Vec<u8> { v.iter().map(|x| *x as u8).collect() };
        for (name, built) in [
            (
                "bytes and floats",
                bar_bound(
                    |b, v| b.bytes("VEC4", false, &as_bytes(v)),
                    |b, v| b.floats("VEC4", v),
                ),
            ),
            (
                "shorts and normalised bytes",
                bar_bound(
                    |b, v| b.ushorts("VEC4", false, v),
                    |b, v| b.bytes("VEC4", true, &as_bytes(&scaled(v, 255.0))),
                ),
            ),
            (
                "bytes and normalised shorts",
                bar_bound(
                    |b, v| b.bytes("VEC4", false, &as_bytes(v)),
                    |b, v| b.ushorts("VEC4", true, &scaled(v, 65535.0)),
                ),
            ),
        ] {
            let got = LoadedBar::load(&built.finish());
            assert_eq!(got.prim().joints, reference.prim().joints, "{name}");
            let step = if name.contains("normalised bytes") {
                1.0 / 255.0
            } else {
                1.0 / 65535.0
            };
            for (a, b) in got.prim().weights.iter().zip(want) {
                for (x, y) in a.iter().zip(b) {
                    assert!((x - y).abs() <= step + 1e-6, "{name}: {a:?} vs {b:?}");
                }
            }
            assert!(got.g.animation_warnings.is_empty(), "{name}");
        }
    }

    /// A vertex with more than four influences keeps its four largest, renormalised; the skin
    /// says how many it had, and a warning says they were cut. Without inverse bind matrices
    /// the identity is used, as the spec says.
    #[test]
    fn more_than_four_influences_keep_the_largest_four_with_a_warning() {
        let mut b = Builder::new("steel");
        // Five joints in a row, each a root: enough to hang a mesh on all of them.
        let joints: Vec<usize> = (0..5)
            .map(|i| b.node(json!({"name": format!("j{i}")})))
            .collect();
        let (mut j0, mut w0, mut j1, mut w1) = (
            vec![[0u16; 4]; 12],
            vec![[0.0f32; 4]; 12],
            vec![[0u16; 4]; 12],
            vec![[0.0f32; 4]; 12],
        );
        for v in 0..12 {
            (j0[v], w0[v]) = bar_binding(BAR[v]);
        }
        // Vertex 5: five influences, the smallest of the first set: kept as it is.
        j0[5] = [0, 1, 2, 3];
        w0[5] = [0.4, 0.3, 0.2, 0.1];
        j1[5] = [4, 0, 0, 0];
        w1[5] = [0.05, 0.0, 0.0, 0.0];
        // Vertex 6: the largest in the second set: sorted first, the smallest of the first set
        // gone, the four renormalised (they summed to 0.95).
        j0[6] = [0, 1, 2, 3];
        w0[6] = [0.05, 0.3, 0.2, 0.1];
        j1[6] = [4, 0, 0, 0];
        w1[6] = [0.35, 0.0, 0.0, 0.0];
        // Vertex 7: a second set that is all zero: four influences, nothing to cut.
        j1[7] = [4, 0, 0, 0];
        let a0 = b.ushorts("VEC4", false, &flat16(&j0));
        let b0 = b.floats("VEC4", &flatf(&w0));
        let a1 = b.ushorts("VEC4", false, &flat16(&j1));
        let b1 = b.floats("VEC4", &flatf(&w1));
        let mesh = b.skinned_mesh(&BAR, &[(a0, b0), (a1, b1)]);
        b.node(json!({"name": "bar", "mesh": mesh, "skin": 0}));
        b.skin("fan", &joints, None);
        let g = parse(&b.finish()).unwrap();
        let skin = &g.skins[0];
        assert_eq!(skin.influences_max, 5);
        assert_eq!(skin.inverse_bind, vec![translation(0.0, 0.0, 0.0); 5]);
        assert_eq!(
            skin.joints,
            [0, 1, 2, 3, 4],
            "the five joints, in file order"
        );
        let prim = &skin.meshes[0].prims[0];
        assert_eq!((prim.joints[5], prim.weights[5]), (j0[5], w0[5]));
        assert_eq!(prim.joints[6], [4, 1, 2, 3]);
        for (got, want) in prim.weights[6].iter().zip([0.35, 0.3, 0.2, 0.1]) {
            assert!((got - want / 0.95).abs() < 1e-6, "{:?}", prim.weights[6]);
        }
        assert_eq!((prim.joints[7], prim.weights[7]), (j0[7], w0[7]));
        assert_eq!(prim.joints[0], [0, 0, 0, 0], "the rest as it was");
        assert_eq!(
            g.animation_warnings,
            [
                "the skin `fan`: up to 5 influences a vertex; the four largest are kept, renormalised"
            ]
        );
        assert_eq!(g.animation().skin.map(|s| s.influences_max), Some(5));
    }

    /// A skin of 256 joints loads, one of 257 is refused with a clear error.
    #[test]
    fn a_skin_of_257_joints_is_refused() {
        for (n, loads) in [(256, true), (257, false)] {
            let mut b = Builder::new("steel");
            let joints: Vec<usize> = (0..n).map(|_| b.node(json!({}))).collect();
            let j = b.ushorts("VEC4", false, &vec![0u16; 4 * BAR.len()]);
            let w = b.floats("VEC4", &flatf(&[[1.0, 0.0, 0.0, 0.0]; BAR.len()]));
            let mesh = b.skinned_mesh(&BAR, &[(j, w)]);
            b.node(json!({"mesh": mesh, "skin": 0}));
            b.skin("many", &joints, None);
            let r = parse(&b.finish());
            if loads {
                let g = r.unwrap_or_else(|e| panic!("256 joints load: {e}"));
                assert_eq!(g.skins[0].joints.len(), 256);
                assert_eq!(g.parts.len(), 256, "every joint is a node of the rig");
            } else {
                let e = r.expect_err("257 joints are refused");
                assert!(
                    e.contains("the skin `many` (0) has 257 joints: at most 256"),
                    "{e}"
                );
            }
        }
    }

    /// A primitive on a skinned node without skin attributes hangs on joint 0 alone, as glTF
    /// defaults it; skin attributes on a node without a skin are drawn unskinned, where the
    /// node has them. Both are said in the warnings.
    #[test]
    fn skin_attributes_and_skins_are_matched_with_a_warning() {
        let mut b = Builder::new("steel");
        let mesh = b.triangle(A);
        let base = b.node(json!({"name": "base", "translation": [0.0, 1.0, 0.0]}));
        let node = b.node(json!({"name": "tag", "mesh": mesh, "skin": 0}));
        b.nodes[base]["children"] = json!([node]);
        b.skin("s", &[base], None);
        let g = parse(&b.finish()).unwrap();
        assert_eq!(g.animation_warnings.len(), 1, "{:?}", g.animation_warnings);
        assert!(
            g.animation_warnings[0].contains(
                "node `tag` (1): a primitive without JOINTS_0 and WEIGHTS_0 is bound to joint 0 alone"
            ),
            "{:?}",
            g.animation_warnings
        );
        let mesh = &g.skins[0].meshes[0];
        assert_eq!((mesh.node, mesh.space), (1, translation(0.0, 1.0, 0.0)));
        assert_eq!(mesh.prims[0].joints, [[0; 4]; 3]);
        assert_eq!(mesh.prims[0].weights, [[1.0, 0.0, 0.0, 0.0]; 3]);
        assert_eq!(g.skins[0].influences_max, 1);
        assert!(g.animation().skin.is_some());

        // The bar's mesh on a node without a skin: a plain model, drawn unskinned.
        let bytes = bar().finish_json(|j| {
            j["nodes"][2].as_object_mut().unwrap().remove("skin");
        });
        let g = parse(&bytes).unwrap();
        assert!(g.skins.is_empty(), "no skin is used");
        // The bar is the base's rigid part (its node hangs under the base, which the clip's
        // chain keeps), unskinned.
        assert!(g.prims.is_empty());
        assert_eq!(g.parts[0].prims.len(), 1);
        assert_eq!(g.parts[0].prims[0].positions.len(), 12);
        assert_eq!(g.animation_warnings.len(), 1, "{:?}", g.animation_warnings);
        assert!(
            g.animation_warnings[0].contains("on a node without a skin is drawn unskinned"),
            "{:?}",
            g.animation_warnings
        );
        assert!(g.animation().skin.is_none());
        // The joints are still the rig (the clip moves the tip), and the rest is the flat
        // loader's.
        assert_eq!(g.parts.len(), 2);
        rest_is_flat(&bytes);
    }

    /// A broken skin is refused, as broken geometry is: inverse bind matrices that are not one
    /// per joint or not matrices, a joint the skin has not, a weight that is negative.
    #[test]
    fn a_broken_skin_is_refused() {
        fn mat4(j: &Value) -> usize {
            j["accessors"]
                .as_array()
                .unwrap()
                .iter()
                .position(|a| a["type"] == "MAT4")
                .unwrap()
        }
        type Edit = Box<dyn FnOnce(&mut Value)>;
        let cases: Vec<(&str, Edit, &str)> = vec![
            (
                "one matrix for two joints",
                Box::new(|j| {
                    let i = mat4(j);
                    j["accessors"][i]["count"] = json!(1)
                }),
                "2 joints but 1 inverse bind matrices",
            ),
            (
                "not matrices",
                Box::new(|j| {
                    let i = mat4(j);
                    j["accessors"][i]["type"] = json!("VEC4")
                }),
                "not floating-point MAT4",
            ),
        ];
        for (what, edit, word) in cases {
            let bytes = bar().finish_json(edit);
            let e = refused(&bytes);
            assert!(e.contains(word), "{what}: {e}");
        }
        // A vertex on a joint the skin has not: the far half on joint 5.
        let b = bar_bound(
            |b, v| {
                let mut v = v.to_vec();
                for k in 6..12 {
                    v[4 * k] = 5;
                }
                b.ushorts("VEC4", false, &v)
            },
            |b, v| b.floats("VEC4", v),
        );
        let e = refused(&b.finish());
        assert!(
            e.contains("a vertex hangs on joint 5 of a skin with 2 joints"),
            "{e}"
        );
        // A negative weight: the weights accessor (floats, VEC4) of the bar, its first value.
        let mut b = bar_bound(
            |b, v| b.ushorts("VEC4", false, v),
            |b, v| b.floats("VEC4", v),
        );
        let a = b
            .accessors
            .iter()
            .position(|a| a["componentType"] == 5126 && a["type"] == "VEC4")
            .unwrap();
        let view = b.accessors[a]["bufferView"].as_u64().unwrap() as usize;
        let at = b.views[view]["byteOffset"].as_u64().unwrap() as usize;
        b.bin[at..at + 4].copy_from_slice(&(-1.0f32).to_le_bytes());
        let e = refused(&b.finish());
        assert!(e.contains("a skin weight is -1"), "{e}");
    }

    /// A point through a glam matrix.
    fn at(m: &Mat4, v: [f32; 3]) -> [f32; 3] {
        m.transform_point3(Vec3::from(v)).to_array()
    }

    /// Two matrices agree within the rounding of the sine of 45 degrees.
    fn close(a: Mat4, b: Mat4) -> bool {
        a.to_cols_array()
            .iter()
            .zip(b.to_cols_array())
            .all(|(x, y)| (x - y).abs() < 1e-4)
    }

    /// The bar's palette at rest for its loaded skin: the identity, whichever frame its node
    /// is in.
    fn rest_palette(b: &LoadedBar) -> Vec<Matrix> {
        let skin = &b.g.skins[0];
        let rig = b.g.rig().unwrap();
        let rest = keyframes::model_space(&rig.parents, &rig.rest);
        keyframes::palette(
            &b.mesh().space_inverse,
            &keyframes::Skin {
                joints: skin.joints.clone(),
                inverse_bind: skin.inverse_bind.clone(),
            },
            |j| rest[skin.joints[j]],
        )
    }

    /// A mesh node moved since the mesh was bound (turned, set down, mirrored) is where the bar
    /// is drawn through and what its palette is made against: the palette undoes it, and the
    /// joints alone place the vertices (glTF ignores the node's transform). A node that mirrors
    /// turns the winding.
    #[test]
    fn a_transformed_mesh_node_is_kept_apart_from_the_skin() {
        let plain = LoadedBar::load(&bar().finish());
        assert!(
            rest_palette(&plain)
                .iter()
                .all(|m| m == &translation(0.0, 0.0, 0.0)),
            "as bound, at rest"
        );
        for (fields, flips) in [
            (json!({"scale": [-1.0, 1.0, 1.0]}), true),
            (
                json!({"translation": [0.0, 0.0, 2.0], "rotation": [0.0, Q, 0.0, Q]}),
                false,
            ),
        ] {
            let bytes = bar().finish_json(|j| {
                let node = j["nodes"][2].as_object_mut().unwrap();
                for (k, v) in fields.as_object().unwrap() {
                    node.insert(k.clone(), v.clone());
                }
            });
            let b = LoadedBar::load(&bytes);
            let xf = Mat4::from_cols_array(&b.mesh().space);
            assert!(close(
                Mat4::from_cols_array(&b.mesh().space_inverse) * xf,
                Mat4::IDENTITY
            ));
            assert_eq!(
                b.prim().indices[0..3],
                if flips { [0, 2, 1] } else { [0, 1, 2] }
            );
            let palette = rest_palette(&b);
            assert!(
                palette.iter().all(|m| m != &translation(0.0, 0.0, 0.0)),
                "the palette undoes the node's transform: {palette:?}"
            );
            // Through the node, a vertex is where it is without the node's transform.
            for v in [7usize, 0] {
                let got = at(
                    &xf,
                    keyframes::skinned(&palette, &b.prim().joints[v], &b.prim().weights[v], BAR[v]),
                );
                let want = at(&Mat4::from_cols_array(&plain.mesh().space), BAR[v]);
                assert!(
                    (got[0] - want[0]).abs() < 1e-4 && (got[1] - want[1]).abs() < 1e-4,
                    "{got:?} vs {want:?}"
                );
            }
            rest_is_flat(&bytes);
        }
    }

    /// The palette of the loaded bar, from its rig, moves the far corner as the rig does by
    /// hand: the clip's quarter turn takes the far bottom corner from (2, 1, 0) to (1, 2, 0)
    /// in the model, the seam's top corner (1, 1.25, 0), shared half by half, to (0.875, 1.125,
    /// 0); half way the far corner is at (1 + sqrt 2, 1 + sqrt 2, 0).
    #[test]
    fn the_palette_of_the_loaded_bar_moves_the_far_vertex_as_the_rig_does() {
        let b = LoadedBar::load(&bar().finish());
        let g = &b.g;
        let skin = &g.skins[0];
        let rig = g.rig().unwrap();
        let bound = keyframes::Skin {
            joints: skin.joints.clone(),
            inverse_bind: skin.inverse_bind.clone(),
        };
        let space = Mat4::from_cols_array(&b.mesh().space);
        let in_model = |palette: &[Matrix], v: usize| -> [f32; 3] {
            at(
                &space,
                keyframes::skinned(palette, &b.prim().joints[v], &b.prim().weights[v], BAR[v]),
            )
        };
        let near =
            |got: [f32; 3], want: [f32; 3]| got.iter().zip(want).all(|(x, y)| (x - y).abs() < 1e-4);
        assert!(near(in_model(&rest_palette(&b), 7), [2.0, 1.0, 0.0]));
        let mut sampler = keyframes::Sampler::default();
        let plays = [keyframes::Played {
            clip: 0,
            start_s: 0.0,
            looped: false,
        }];
        let pose = sampler.pose(&rig, &plays, 1.0);
        let palette = keyframes::palette(&b.mesh().space_inverse, &bound, |j| pose[skin.joints[j]]);
        // A joint's palette, drawn through the bar's frame, is its posed global times its
        // inverse bind: the rig by hand.
        for j in 0..2 {
            assert!(close(
                space * Mat4::from_cols_array(&palette[j]),
                Mat4::from_cols_array(&keyframes::mul(&pose[j], &skin.inverse_bind[j]))
            ));
        }
        assert!(
            near(in_model(&palette, 7), [1.0, 2.0, 0.0]),
            "{:?}",
            in_model(&palette, 7)
        );
        assert!(
            near(in_model(&palette, 0), [0.0, 1.0, 0.0]),
            "the near corner stays"
        );
        assert!(
            near(in_model(&palette, 2), [0.875, 1.125, 0.0]),
            "the seam blends"
        );
        // Half way: 45 degrees.
        let half = sampler.pose(&rig, &plays, 0.5);
        let palette = keyframes::palette(&b.mesh().space_inverse, &bound, |j| half[skin.joints[j]]);
        let q = std::f32::consts::FRAC_1_SQRT_2;
        assert!(
            near(in_model(&palette, 7), [1.0 + q, 1.0 + q, 0.0]),
            "{:?}",
            in_model(&palette, 7)
        );
        // Stopped: the rest pose again.
        let rest = sampler.pose(&rig, &[], 9.0);
        let palette = keyframes::palette(&b.mesh().space_inverse, &bound, |j| rest[skin.joints[j]]);
        assert!(near(in_model(&palette, 7), [2.0, 1.0, 0.0]));
    }
    #[test]
    fn channels_that_move_nothing_here_are_left_out() {
        // A node given as a matrix, a morph target, a node outside the scene and a node the
        // scene reaches twice: the model loads as it always did.
        let mut b = Builder::new("steel");
        let (m, m2) = (b.triangle(A), b.triangle(B));
        let plain = b.node(json!({"mesh": m}));
        let matrix = b.node(json!({
            "mesh": m2,
            "matrix": [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 2.0, 0.0, 1.0],
        }));
        let twice = b.node(json!({"mesh": m}));
        let outside = b.node(json!({"mesh": m, "translation": [3.0, 0.0, 0.0]}));
        b.nodes[plain]["children"] = json!([twice]);
        b.nodes[matrix]["children"] = json!([twice]);
        let (t, v3, w) = (
            b.floats("SCALAR", &[0.0]),
            b.floats("VEC3", &[0.0; 3]),
            b.floats("SCALAR", &[0.0]),
        );
        b.animations.push(json!({
            "name": "mixed",
            "samplers": [{"input": t, "output": v3}, {"input": t, "output": w}, {"input": t, "output": v3}, {"input": t, "output": v3}],
            "channels": [
                {"sampler": 0, "target": {"node": matrix, "path": "translation"}},
                {"sampler": 1, "target": {"node": plain, "path": "weights"}},
                {"sampler": 2, "target": {"node": outside, "path": "translation"}},
                {"sampler": 3, "target": {"node": twice, "path": "translation"}},
            ],
        }));
        let bytes = b.finish_json(|j| j["scenes"][0]["nodes"] = json!([plain, matrix]));
        let g = parse(&bytes).unwrap();
        assert!(g.parts.is_empty() && g.clips.is_empty());
        // Each channel says why it went, then the animation.
        assert_eq!(g.animation_warnings.len(), 5, "{:?}", g.animation_warnings);
        for (i, word) in [
            "given as a matrix",
            "morph targets",
            "reaches the node 0 times",
            "reaches the node 2 times",
        ]
        .into_iter()
        .enumerate()
        {
            assert!(
                g.animation_warnings[i].contains(word),
                "{:?}",
                g.animation_warnings
            );
        }
        assert!(
            g.animation_warnings[4].contains("left out"),
            "{:?}",
            g.animation_warnings
        );
        let flat = flat_parse(&bytes).unwrap();
        assert_eq!(g.prims, flat.prims);
        assert_eq!(g.materials, flat.materials);
    }
}
