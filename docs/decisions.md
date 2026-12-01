# Decisions

What was decided for VisionCraft, why, what was rejected instead, and when to look at it again.
One dated section per decision, newest first.

## The camera's depth buffer is reversed-Z, and the host's projection stays standard

*Decided 30 November 2026 (v17).*

**What.** Every depth buffer the camera fills (`Depth32Float`: the depth pre-pass, the forward,
transparent, glass, sky, ground, sea and rain passes over it, and each planar water reflection's)
is reversed-Z: cleared to 0, the near plane at 1, tested with `Greater` or `GreaterEqual` (`Equal`
stays where it was, on the cutouts and the impostors over the pre-pass). `Renderer::set_camera`
still takes a standard projection with depth 0..1. The renderer keeps it for everything it
computes itself (culling, `shadow::near_far` and the cascades' splits, the water ranking, LOD,
`project`), and `write_globals` gives the GPU the reversed copy (`projection::reverse_z`: each
column's z becomes w - z, exact for glam's matrices and `perspective_infinite_reverse_rh` bit for
bit). The shadow cascades, the snow cover map, the impostor bakes and the hardware calibration
stay standard Z: they are orthographic maps, and nothing is gained by turning them. In WGSL one
constant, `FAR_DEPTH`, with four helpers (`before_far`, `nearer`, `at_far`, `in_front_of_near`),
stands for the buffer's reads and writes; `linear_depth_of` solves the general matrix, so the
linear depth every screen-space pass reads is unchanged. The pixel ray through a point of the
screen (`ndc_ray`) is taken from the projection, not from a point reconstructed at one depth.

The public side is `projection::perspective(fov, aspect, near, far)`, with no far plane the
infinite one, and `projection::depth_resolution(proj, distance)`, the smallest gap the buffer
tells apart at a distance. No host has to change anything: a standard projection renders the
same picture, within the precision.

**Why.** A standard depth buffer tells two surfaces apart from `2^-24 x distance^2 / near` on:
with a 10 cm near plane 9.6 cm at 400 m and 60 cm at 1 km, with 1 cm ten times less. GameCraft
wants what a character holds drawn from 1 cm from the eye (its `docs/decisions.md`, 2026-11-30:
at a cheek weld the rifle's receiver is 5 to 10 cm away), and measured that with a 1 cm near
plane a box 12 cm inside a wall showed through from 400 m and a room 7 m behind a facade from
2 km. A reversed buffer resolves `2^-24 x distance` at any near plane: 0.024 mm at 400 m, 0.12 mm
at 2 km, 0.3 mm at 5 km. (GameCraft's table row "400 m, reversed-Z: 2.4 cm" should read
0.024 mm: 400 m x 2^-24 is 2.4e-5 m.)

**Rejected.** A separate pass with its own projection for what is held, over a cleared or a
partitioned depth range: it needs a second set of shadows, occlusion and haze that agree with the
frame's, and a depth-tested overlay that matches both. A float buffer with a logarithmic depth
in the shaders: writes to `frag_depth` in every stage, and no early depth test.

**Tests.** `tests/depth.rs`: a box 12 cm inside a wall stays hidden from 400 m and a room 7 m
behind a facade from 2 km with a 1 cm near plane and an infinite far plane (on llvmpipe 127 and
4916 pixels showed through before, 0 after); what is 2 cm from the eye is drawn and 0.2 cm is
clipped; an infinite far plane keeps the sky, the ground and the overlay; the sky seen from 6 km
out does not depend on the near plane. **Look again** when a host wants to read the depth buffer
itself (a depth-of-field of its own, a pick): give it the reversed matrix with it.

## Mesh arenas grow by copy only while they are small, and a host can reserve their room

*Decided 30 November 2026 (v16).*

**What.** Three things about the mesh arenas (`batch.rs` `MeshRanges`, `Renderer::arenas`).

*(a) An arena grows by copy only up to `ARENA_COPY_LIMIT`* (2 097 152 vertices, 88 MiB of vertex
data at 44 bytes each). From its floor of 65 536 it doubles as before, copying what it holds
into the larger buffers. Once the capacity it would grow to passes the limit, the full arena
stays as it is and `Renderer::place` starts a new one beside it, with the larger of the mesh's
own need and the last arena's capacity (within the device's largest buffer, as always). Nothing
large is ever copied and no mesh moves. The new arena gets its weight buffer, and its skin
stream when its first skinned mesh arrives, like any other. A growth that only enlarges the
index room copies the index buffer alone.

*(b) `Renderer::reserve_meshes(vertices, indices)`* tells the renderer how much is still
coming. When the last arena's free room is short of either, arenas sized to the request start
before anything is uploaded (each at the device's largest buffer; a larger request is split
evenly over as many as it needs), and nothing is copied. A second call counts the room the
first one made, so a host that knows its scene's size (GameCraft's project open) calls it once,
before the uploads. VisionCraft's own scenes need not call it.

*(c) Within a pipeline the batches draw by arena, nearest first within it* (`Batches::emit`).
Before, they drew by distance alone, so with several arenas the meshes of two arenas alternated
and nearly every draw switched: the town of the renderer's bench issued 472 calls in a frame
with five arenas, 1 868 arena binds. A switch is four buffer binds and ends an indirect run;
with the arena first in the order it happens once a pipeline (20 calls, 60 binds). Front to
back is kept inside an arena: the depth pre-pass shades cheaply what it overdraws there, and
the forward pass keeps its early depth rejection.

**Why.** GameCraft's town (300 roads of 8 km, 50 000 houses, an 8 km terrain) measured about
3.5 s of its 8.9 s first scene in mesh upload and named the arena's doubling: every doubling
makes new vertex, index and weight buffers and copies all they hold in a submitted encoder, up
to about 1.4 GB, twice. A large `ARENA_FLOOR` (2^25 vertices, in a scratch copy) took 2.0-2.8 s
off its roads, terrain and far meshes, but a garden would then pay 1.7 GB of buffers for its
first mesh. Copying only while small leaves a small world at what it used before, and takes
the large copies from a large one: in the renderer's bench (`bench_uploads`: the town as
GameCraft uploads it, 8.4 Mi vertices) the uploads copy 138 MB where the growth by copy copied
1.80 GB, and nothing with the hint; a small world of 2 000 meshes copies 0.26 MB instead of
3.7 MB (its index room outgrew the first arena once). The new arena takes the last one's
capacity, not twice it: doubling along the list would hold nearly twice what the in-place
doubling held for a scene just above a power of two (62 Mi vertices of buffers for 33 Mi and
one vertex).

The measurement also says what this does not do. On the build server's llvmpipe the wall time
of the uploads did not follow the bytes: 1.80 GB of buffer copies costs 0.7-0.9 s there and
overlaps the packing and the writes, so the town's uploads took 1.5-1.6 s before and after,
with or without the hint.

**Rejected.** A large `ARENA_FLOOR`. Doubling across the list (each new arena twice the last).
Sorting by arena alone. An arena a mesh, or a type (a bind a mesh: thousands of calls in the
browser). Copying what an arena holds rather than the whole old buffer (a growth is triggered
by fullness: less than a mesh is gained).

**Revisit when** GameCraft measures this build: if its first scene still spends seconds in
upload, time the growths' allocations and submissions apart from the copies and from the
writes, in its own (WASM) build. A device whose `max_buffer_size` is below the limit grows by
copy to the cap and starts a new arena, as before. Meshes with many indices a vertex (terrain:
six) have index-only growths that the vertex limit does not bound. A host that over-reserves
keeps the difference allocated (the last arena could give unused room back once its uploads
end). A single mesh past 2 Mi vertices makes every later arena its size.

## Skinning reads its joint palettes in the vertex stage, and poses normals as it poses positions

*Decided 30 November 2026 (v14), written down on the lane's review (v14c).*

**What.** Two things about GPU skinning (`Renderer::add_skinned_item`) that are not obvious from
the code.

*(a) The palettes are one read-only storage buffer, read in the **vertex stage** (group 0,
binding 9 of every pass's globals).* That is core WebGPU only. WebGPU's compatibility mode, the
subset that runs on OpenGL ES 3.1 and D3D11, gives `maxStorageBuffersInVertexStage` a default of
zero (restriction 18 of the gpuweb proposal: GLES 3.1 allows no storage blocks in a vertex
shader, and many devices in the field have none), so the globals' bind group layout does not
validate there; and on wgpu's own GLES backend the buffer only exists where the driver reports
vertex storage blocks (`DownlevelFlags::VERTEX_STORAGE`). The binding is in every renderer's
layout, skinned items or not: **VisionCraft needs a core WebGPU implementation** (Chromium on
Vulkan, Metal or D3D12), on every page it is embedded in.

*(b) A skinned normal is `normalize(sum_k w_k * mat3(P[j_k]) * n)`: the palette matrix is
applied to the normal as it is, with **no inverse transpose**.* This assumes rigid joints (a
rotation and a translation each: GameCraft's skeleton) and a uniform scale in the palette. Under
a shear or a non-uniform scale in a joint matrix the positions are right and the normals are
not (too long or short across the squash), so the shading of a squashed part is off.

**Why.** *(a)* One storage binding in group 0 costs no pipeline a fifth bind group and lets the
gathered batches draw a whole crowd in one call, whatever joints each character is on. The
alternatives are worse: palettes as instance attributes (a joint matrix is four `vec4`: 296
attributes for GameCraft's 74 joints, where a vertex layout allows 16), or a uniform buffer
with a dynamic offset per character, which is one draw per instance. *(b)* One WGSL function (`skin`) poses a vertex for the depth
pre-pass, the shadow passes and the forward pass with the same expression in the same order
(`@invariant` depth, the forward pass's Equal test). An inverse transpose would be three more
matrix multiplies per joint per vertex in each of them, or a second matrix per joint uploaded,
for a difference no rigid skeleton can show.

**Rejected.** *(a)* A uniform buffer per character with dynamic offsets (no batching);
conditional layouts for compatibility mode (a second renderer to keep and to test on hardware
nobody here has). *(b)* A 3x3 inverse transpose per joint in the palette (twice the bytes and
the uploads); the inverse in the vertex stage (a 4x4 inverse per joint per vertex).

**Revisit when** *(a)* a compatibility-mode device (an old Android phone, a school PC without
D3D12) must show the scene at all: the layout can be made without binding 9 where
`max_storage_buffers_in_vertex_stage` is zero, and characters then draw unskinned or not at all;
*(b)* a host poses a joint with a non-uniform scale or a shear that shows (a squash-and-stretch
rig): `MeshSkin` can grow an optional normal matrix per joint, which `skin` uses when the
stream says so.

## Skinned items stay out of the cached far shadow cascade and out of the snow cover map

*Decided 30 November 2026 (v14), agreed with GameCraft; the snow cover map added the same day
on the lane's review (v14c).*

**What.** A skinned item (`Renderer::add_skinned_item`: a character posed on the GPU by a joint
palette per instance, `set_instance_palette`) casts a shadow into every cascade but the cached
far one. With the default camera and the 80 m shadow distance, that is up to 24 m from the eye at
HIGH and ULTRA (four cascades, splits at 4.4, 10.3 and 24 m) and up to 21 m at MEDIUM and LOW
(two cascades, the first to 21.4 m). Beyond that a walking character has no shadow. The item is
in no snow cover map either (the top-down depth map of what stands over the ground round the
eye, which keeps the snow off the ground under things): a character leaves the snow under it
as it was.

**Why.** Both maps are kept from frame to frame and drawn again only when something reaches
into them: the far cascade when the camera leaves its margin, the sun moves or the scene
changes; the cover map when something over its square moves. It is the expensive cascade (its
map holds the whole scene), and the cover map is drawn for every frame a mover crosses its
square. A character's palette changes with every frame it animates, so a skinned item in either
map would have it redrawn every animated frame. At far-cascade distance a character's shadow is
a few texels wide, and the dry patch of ground under a character is a metre or two, under its
own feet.

**Rejected.** Drawing skinned items into the far map or the cover map every frame (the map's
cost on every animated frame); redrawing every n-th frame for them (a shadow or a dry patch that
trails a walking character).

**Revisit when** playtests show a missing far shadow that matters (a large creature, a low sun
throwing a long shadow), or when a stand-in caster of a few unskinned blobs, as trees have
(`set_item_shadow_caster`), could shadow at distance; and when a character that stands still
for a while should clear the snow under it (the cover map could take a skinned item whose
palette did not change since the last time it was drawn).

## A skinned mesh is posed in the space of its node, and shows its finest level at every distance

*Decided 30 November 2026 (v14b).*

**What.** A glTF mesh with a skin (glTF 2.0, "Skins") keeps its vertices in bind space, as the
file has them. The scene draws each skinned mesh of a model as one `Renderer::add_skinned_item`,
an instance per placement, whose instance matrix is the placement through the mesh node's
transform; while a clip plays it writes each instance's palette with `set_instance_palette`:
`inverse(node) * global(joint) * inverse bind`, per joint (`visioncraft_core::keyframes::palette`).
The node's transform cancels, as glTF ignores it for a skinned mesh: the joints alone place the
vertices. The rest pose (no clip, or stopped) is the palette of the joints at their rest
transforms, the identity where the file was bound where it rests. The joints are nodes of the
rig: a clip moves them as any node, and `query.part_pose` names them. A skinned catalogue asset
draws the skinned meshes of its finest resident level at every distance; its rigid parts keep
their levels of detail.

**Why.** One item per skinned mesh makes several placements of a model instances, and
`set_instance_palette` is the renderer's per-frame path: nothing is sorted, no shadow cache is
dropped, one buffer write per item per frame. Vertices in bind space keep the loader's contract
(positions as in the file), and for a file bound under its node the rest palette is the identity:
an item is at rest the moment it is made, with nothing written. A skinned item has one level of
detail in the renderer (v14: no dissolve, no impostor, drawn as itself at every distance), so the
skinned meshes of several levels of one asset would all be drawn at once: the finest resident one
is drawn alone.

**Rejected.** Posing on the CPU, vertex by vertex (a buffer upload per frame per mesh, and no
use of the GPU skinning the renderer has). `set_skinned_instances` every frame (a scene change:
the bounds again and every shadow cache dropped, once a frame). Folding the mesh node's
transform into the vertices at load (the rest palette would not be the identity, and a node
moved after binding would drag the mesh, which glTF says it must not).

**Revisit when** the renderer grows a skinned item with levels (several skinned meshes at
distances, chosen per cell as `add_lod_item` does), when a host wants walking characters that
carry their palette along (`set_skinned_instances` per frame for a crowd), or when a file binds
a mesh in a frame other than its node's and its rest bounds (taken under the node) are seen to
be off.
