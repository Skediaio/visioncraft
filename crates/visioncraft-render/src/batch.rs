//! Instances of every item in one buffer, and the frame's batches gathered from it on the GPU;
//! the meshes' vertices and indices in shared arenas.
//!
//! Every item keeps its instance matrices in a range of one shared buffer ([`InstancePool`])
//! instead of a buffer of its own. A frame plans its passes' draws first (`lib.rs`, `plan_items`):
//! the visible instances of all items that share a mesh, a material and a pipeline become one
//! draw, their pool indices listed one after another. [`Gather`] copies those instances into a
//! frame buffer in that order before the first pass (one compute dispatch per storage binding
//! the frame needs), so a scene of hundreds of plantings, rocks and furniture pieces costs a
//! draw per kind of thing instead of a draw per item (each draw is a few calls into the
//! browser's WebGPU).
//!
//! The static meshes' vertices and indices lie in shared arenas, a vertex buffer and an index
//! buffer each ([`MeshRanges`]): a mesh holds ranges of both in one arena, and a draw names its
//! index range and its base vertex, so a pass binds an arena's buffers once instead of per mesh.
//! An arena doubles by copy while it is small ([`ARENA_COPY_LIMIT`]); past that a full arena
//! stays as it is and a new one starts beside it, so nothing large is ever copied.
//!
//! A batch spans items with several materials (the same texture set): the gather gives each
//! copied instance its material's row and the batch's mesh in the spare components of its
//! matrix ([`GatherList`]), so a draw needs no per-material binding.

use std::ops::Range;

/// Bytes of one instance (a 4x4 float matrix).
pub const INSTANCE_BYTES: u64 = 64;

/// Ranges of a buffer of `capacity` elements handed out and given back. A freed range joins its
/// free neighbours, so what is handed out again is never more than what is free.
#[derive(Default)]
pub struct Ranges {
    capacity: u32,
    /// The first element never handed out.
    end: u32,
    /// By start; no two touch.
    free: Vec<Range<u32>>,
}

impl Ranges {
    pub fn new(capacity: u32) -> Self {
        Self {
            capacity,
            ..Self::default()
        }
    }

    /// The start of `n` free elements, or `None` when there is no room.
    pub fn alloc(&mut self, n: u32) -> Option<u32> {
        if n == 0 {
            return Some(0);
        }
        // The smallest free range that fits.
        if let Some((i, _)) = self
            .free
            .iter()
            .enumerate()
            .filter(|(_, r)| r.len() >= n as usize)
            .min_by_key(|(_, r)| r.len())
        {
            let r = self.free.remove(i);
            if r.len() > n as usize {
                self.free.insert(i, r.start + n..r.end);
            }
            return Some(r.start);
        }
        (self.end + n <= self.capacity).then(|| {
            self.end += n;
            self.end - n
        })
    }

    /// Whether `alloc(n)` has room now.
    pub fn fits(&self, n: u32) -> bool {
        n == 0
            || self.end.saturating_add(n) <= self.capacity
            || self.free.iter().any(|r| r.len() >= n as usize)
    }

    /// The most `alloc` could hand out in one piece: the largest free range, or the room at
    /// the end.
    pub fn room(&self) -> u32 {
        self.capacity
            .saturating_sub(self.end)
            .max(self.free.iter().map(|r| r.len() as u32).max().unwrap_or(0))
    }

    /// The elements handed out so far from the start (the high-water mark).
    #[cfg(test)]
    pub fn used(&self) -> u32 {
        self.end
    }

    /// A capacity that has room for `n` more elements: this one doubled, or just enough, at
    /// most `max`; `None` when even the elements handed out do not fit `max`.
    pub fn grown(&self, n: u32, max: u32) -> Option<u32> {
        let need = self.end.saturating_add(n);
        (need <= max).then(|| need.max(self.capacity.saturating_mul(2)).max(1))
    }

    pub fn capacity(&self) -> u32 {
        self.capacity
    }

    /// The buffer grew (or was made): `capacity` elements can be handed out.
    pub fn set_capacity(&mut self, capacity: u32) {
        self.capacity = capacity;
    }

    pub fn release(&mut self, start: u32, n: u32) {
        if n == 0 {
            return;
        }
        let (mut lo, mut hi) = (start, start + n);
        // The free range just before it, then the one just after, join it.
        if let Some(i) = self.free.iter().position(|r| r.end == lo) {
            lo = self.free.remove(i).start;
        }
        if let Some(i) = self.free.iter().position(|r| r.start == hi) {
            hi = self.free.remove(i).end;
        }
        if hi == self.end {
            self.end = lo;
            return;
        }
        let at = self.free.partition_point(|r| r.start < lo);
        self.free.insert(at, lo..hi);
    }
}

/// `count` elements from `first`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Span {
    pub first: u32,
    pub count: u32,
}

impl Span {
    pub fn new(first: u32, count: u32) -> Self {
        Self { first, count }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.count as usize
    }

    pub fn range(&self) -> Range<u32> {
        self.first..self.first + self.count
    }
}

/// Where a mesh's data lies: the arena (`Renderer::arenas`) and its spans, in vertices and in
/// indices.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Placement {
    pub arena: u32,
    pub vertices: Span,
    pub indices: Span,
}

/// Vertices, and indices, an arena is given at least when it first grows (so a scene of many
/// small meshes does not regrow its buffers at every one).
const ARENA_FLOOR: u32 = 1 << 16;

/// The vertex capacity up to which an arena grows by copy ([`MeshRanges::growth`]): 2 Mi
/// vertices, 88 MiB of vertex data at 44 bytes each, as much again for the indices and the layer
/// weights. Up to here a doubling copies what a small world holds. Beyond it the full arena stays
/// as it is and a new one starts beside it, because every further doubling would copy hundreds
/// of MiB in one go (GameCraft's town: up to 1.4 GB, twice, in its first scene).
pub const ARENA_COPY_LIMIT: u32 = 1 << 21;

/// The most arenas one reserve ([`MeshRanges::reserve`]) starts: 65 536 of the device's largest
/// buffer is more than any device holds, and a request past it (a host's overflow) would
/// otherwise be divided for a long time before the first buffer fails to be made.
pub const RESERVE_ARENAS_MAX: u64 = 1 << 16;

/// How room is made for a mesh that fits in no arena ([`MeshRanges::growth`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Growth {
    /// The last arena gets this capacity (vertices, indices): its larger buffers are made and
    /// what it holds is copied to them ([`MeshArena::grow`]), so its meshes keep their place.
    Copy((u32, u32)),
    /// A new arena starts with this capacity (vertices, indices). Nothing is copied and no mesh
    /// moves.
    New((u32, u32)),
}

/// The ranges of every arena: its vertex ranges and its index ranges. A mesh takes a range of
/// both in the same arena.
#[derive(Default)]
pub struct MeshRanges {
    arenas: Vec<(Ranges, Ranges)>,
}

impl MeshRanges {
    pub fn len(&self) -> usize {
        self.arenas.len()
    }

    /// Elements handed out from the starts of all arenas (the high-water mark).
    #[cfg(test)]
    pub fn used(&self) -> u32 {
        self.arenas.iter().map(|(v, i)| v.used() + i.used()).sum()
    }

    /// Starts arena `len()` without capacity (`grow` gives it one).
    pub fn push(&mut self) -> usize {
        self.arenas.push((Ranges::default(), Ranges::default()));
        self.arenas.len() - 1
    }

    /// Where a mesh of `vertices` vertices and `indices` indices fits: a free range of an earlier
    /// arena first, then the room at the end of the last one; `None` in none.
    pub fn alloc(&mut self, vertices: u32, indices: u32) -> Option<Placement> {
        let (n, (last, earlier)) = (self.arenas.len(), self.arenas.split_last_mut()?);
        let place = |a: usize, (v, i): &mut (Ranges, Ranges)| {
            if !(v.fits(vertices) && i.fits(indices)) {
                return None;
            }
            let vs = v.alloc(vertices)?;
            let is = i.alloc(indices)?;
            Some(Placement {
                arena: a as u32,
                vertices: Span::new(vs, vertices),
                indices: Span::new(is, indices),
            })
        };
        for (a, ranges) in earlier.iter_mut().enumerate() {
            if let Some(p) = place(a, ranges) {
                return Some(p);
            }
        }
        place(n - 1, last)
    }

    pub fn release(&mut self, p: &Placement) {
        let Some((v, i)) = self.arenas.get_mut(p.arena as usize) else {
            return;
        };
        v.release(p.vertices.first, p.vertices.count);
        i.release(p.indices.first, p.indices.count);
    }

    /// The capacities arena `i` needs to take a mesh of `vertices` vertices and `indices` indices
    /// more (as `Ranges::grown`, `max` the vertex and the index cap); `None` when it cannot, and
    /// another arena has to start.
    pub fn grow(
        &self,
        i: usize,
        vertices: u32,
        indices: u32,
        [max_v, max_i]: [u32; 2],
    ) -> Option<(u32, u32)> {
        let (v, ix) = self.arenas.get(i)?;
        let cv = if v.fits(vertices) {
            v.capacity()
        } else {
            v.grown(vertices, max_v)?
        };
        let ci = if ix.fits(indices) {
            ix.capacity()
        } else {
            ix.grown(indices, max_i)?
        };
        Some((
            cv.max(ARENA_FLOOR).min(max_v),
            ci.max(ARENA_FLOOR).min(max_i),
        ))
    }

    /// Arena `i`'s capacities, as its buffers were made with them ([`Self::set_capacity`]).
    pub fn capacity(&self, i: usize) -> (u32, u32) {
        self.arenas
            .get(i)
            .map(|(v, ix)| (v.capacity(), ix.capacity()))
            .unwrap_or_default()
    }

    /// Arena `i`'s buffers were made with these capacities.
    pub fn set_capacity(&mut self, i: usize, vertices: u32, indices: u32) {
        let Some((v, ix)) = self.arenas.get_mut(i) else {
            return;
        };
        v.set_capacity(vertices);
        ix.set_capacity(indices);
    }

    /// What makes room for a mesh of `vertices` vertices and `indices` indices that fits in no
    /// arena, `max` the vertex and the index cap (the device's largest buffer). The last arena
    /// grows by copy while the capacity it would grow to ([`Ranges::grown`]) stays within
    /// [`ARENA_COPY_LIMIT`] vertices and the caps ([`Growth::Copy`]); past that it stays as it is
    /// and a new arena starts beside it ([`Growth::New`]) with the larger of the mesh's own need
    /// and the last one's capacity, the caps as always: nothing is copied and no mesh moves. The
    /// first arena starts at [`ARENA_FLOOR`] or the mesh's need. `Err` when the mesh alone is
    /// past the caps.
    pub fn growth(
        &self,
        vertices: u32,
        indices: u32,
        [max_v, max_i]: [u32; 2],
    ) -> Result<Growth, String> {
        if vertices > max_v || indices > max_i {
            return Err(format!(
                "a mesh of {vertices} vertices and {indices} indices is larger than the device's largest buffer"
            ));
        }
        let Some((last_v, last_i)) = self.arenas.last() else {
            return Ok(Growth::New((
                vertices.max(ARENA_FLOOR).min(max_v),
                indices.max(ARENA_FLOOR).min(max_i),
            )));
        };
        match self.grow(self.arenas.len() - 1, vertices, indices, [max_v, max_i]) {
            Some(capacity) if capacity.0 <= ARENA_COPY_LIMIT => Ok(Growth::Copy(capacity)),
            _ => Ok(Growth::New((
                vertices.max(last_v.capacity()).max(ARENA_FLOOR).min(max_v),
                indices.max(last_i.capacity()).max(ARENA_FLOOR).min(max_i),
            ))),
        }
    }

    /// The most the last arena could hand out in one piece, in vertices and in indices
    /// (`Ranges::room`); `None` without an arena.
    pub fn free_room(&self) -> Option<(u32, u32)> {
        self.arenas.last().map(|(v, ix)| (v.room(), ix.room()))
    }

    /// Arenas for a hint of `vertices` vertices and `indices` indices more
    /// (`Renderer::reserve_meshes`), the caps as `u64`: their indices, in order (none when the
    /// last arena's free room covers the request in both). Sized to the request, each at the
    /// caps at most: a request beyond them is split evenly over as many arenas as they need, up
    /// to [`RESERVE_ARENAS_MAX`] a call (what is past them finds room as any mesh does). Their
    /// capacities are set here; nothing is copied.
    pub fn reserve(
        &mut self,
        vertices: u64,
        indices: u64,
        [max_v, max_i]: [u64; 2],
    ) -> Range<usize> {
        let first = self.arenas.len();
        if self
            .free_room()
            .is_some_and(|(v, ix)| u64::from(v) >= vertices && u64::from(ix) >= indices)
        {
            return first..first;
        }
        let count = vertices
            .div_ceil(max_v)
            .max(indices.div_ceil(max_i))
            .min(RESERVE_ARENAS_MAX);
        let (mut v, mut ix) = (vertices, indices);
        for left in (1..=count).rev() {
            let capacity = (
                v.div_ceil(left).min(max_v) as u32,
                ix.div_ceil(left).min(max_i) as u32,
            );
            let i = self.push();
            self.set_capacity(i, capacity.0, capacity.1);
            v -= u64::from(capacity.0);
            ix -= u64::from(capacity.1);
        }
        first..self.arenas.len()
    }
}

/// Bytes of a terrain chunk's layer weights per vertex (eight u8, vertex slot 2).
pub const WEIGHT_BYTES: u64 = 8;
/// Bytes of a skinned vertex's joints and weights (four u16 each, vertex slot 3 of the skinned
/// pipelines: `lib.rs` `skin_layout`).
pub const SKIN_BYTES: u64 = 16;
/// Bytes of one joint matrix of a palette ([`PalettePool`]).
pub const JOINT_BYTES: u64 = 64;

// What the arena growths (`MeshArena::grow`) copied on this thread so far: all of it, and the
// part by growths that ended past `ARENA_COPY_LIMIT`. Tests and the bench read what a scene's
// uploads copied. Per thread, as the tests run in parallel.
#[cfg(test)]
thread_local! {
    static COPIED: std::cell::Cell<(u64, u64)> = const { std::cell::Cell::new((0, 0)) };
}

/// Bytes the arena growths ([`MeshArena::grow`]) copied on this thread so far: all of it, and
/// the part of growths that ended with more vertices than [`ARENA_COPY_LIMIT`] (none, as
/// [`MeshRanges::growth`] grows by copy only within the limit).
#[cfg(test)]
pub fn copied_bytes() -> (u64, u64) {
    COPIED.with(|c| c.get())
}

/// One vertex buffer and one index buffer for many meshes: an arena of [`MeshRanges`], with a
/// buffer of layer weights for the terrain chunks among them, and one of skin data for the
/// skinned meshes among them.
pub struct MeshArena {
    pub vertices: wgpu::Buffer,
    pub indices: wgpu::Buffer,
    /// A terrain chunk's layer weights, eight u8 per vertex of `vertices` at the vertex's own
    /// index (zero for every other mesh): the fetch of vertex slot 2 follows the same vertex
    /// index as the others, so they cannot live in a buffer of the chunk's own.
    pub weights: wgpu::Buffer,
    /// A skinned mesh's joints and weights, [`SKIN_BYTES`] per vertex of `vertices` at the
    /// vertex's own index, as the weights. Made (`ensure_skin`) when the first skinned mesh is
    /// placed here: an arena without one costs nothing, and a full one would cost 16 bytes a
    /// vertex, a third of its vertex buffer's 44.
    pub skin: Option<wgpu::Buffer>,
    /// Bytes of one vertex.
    stride: u64,
    /// Vertices and indices the buffers hold.
    capacity: (u32, u32),
}

impl MeshArena {
    /// Buffers for `capacity` vertices of `stride` bytes and as many indices.
    pub fn new(device: &wgpu::Device, capacity: (u32, u32), stride: u64) -> Self {
        let buffer = |label: &str, bytes: u64, usage: wgpu::BufferUsages| {
            arena_buffer(device, label, bytes, usage)
        };
        Self {
            vertices: buffer(
                "vertex arena",
                u64::from(capacity.0) * stride,
                wgpu::BufferUsages::VERTEX,
            ),
            indices: buffer(
                "index arena",
                u64::from(capacity.1) * 4,
                wgpu::BufferUsages::INDEX,
            ),
            weights: buffer(
                "weight arena",
                u64::from(capacity.0) * WEIGHT_BYTES,
                wgpu::BufferUsages::VERTEX,
            ),
            skin: None,
            stride,
            capacity,
        }
    }

    /// The arena's skin buffer, made when it has none (for the `capacity` vertices it holds).
    pub fn ensure_skin(&mut self, device: &wgpu::Device) -> &wgpu::Buffer {
        self.skin.get_or_insert_with(|| {
            arena_buffer(
                device,
                "skin arena",
                u64::from(self.capacity.0) * SKIN_BYTES,
                wgpu::BufferUsages::VERTEX,
            )
        })
    }

    /// The bytes of the buffers the arena holds: vertices, indices, layer weights, and its
    /// skin stream when it has one.
    #[cfg(test)]
    pub fn bytes(&self) -> u64 {
        self.vertices.size()
            + self.indices.size()
            + self.weights.size()
            + self.skin.as_ref().map_or(0, |s| s.size())
    }

    /// The joints and weights of the vertices `first..` of the arena get `bytes`
    /// ([`SKIN_BYTES`] each).
    pub fn write_skin(&self, queue: &wgpu::Queue, first: u32, bytes: &[u8]) {
        if let Some(skin) = &self.skin
            && !bytes.is_empty()
        {
            queue.write_buffer(skin, u64::from(first) * SKIN_BYTES, bytes);
        }
    }

    /// Larger buffers (for `capacity` vertices and indices); what the old ones hold is copied to
    /// the start of the new ones, so every range keeps its place. The vertex, weight and skin
    /// buffers are made again only when the vertex capacity changes: an arena that outgrows its
    /// index room alone keeps them (the vertex and weight buffers are four fifths of what a
    /// growth would copy, at every index doubling). Recorded in `encoder`: submit it before a
    /// frame uses the arena.
    pub fn grow(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        capacity: (u32, u32),
    ) {
        let mut copied = 0u64;
        let mut count = |bytes: u64| {
            copied += bytes;
            bytes
        };
        let mut indices = arena_buffer(
            device,
            "index arena",
            u64::from(capacity.1) * 4,
            wgpu::BufferUsages::INDEX,
        );
        encoder.copy_buffer_to_buffer(&self.indices, 0, &indices, 0, count(self.indices.size()));
        std::mem::swap(&mut indices, &mut self.indices);
        drop(indices);
        if capacity.0 != self.capacity.0 {
            let mut grown = MeshArena::new(device, (capacity.0, 0), self.stride);
            encoder.copy_buffer_to_buffer(
                &self.vertices,
                0,
                &grown.vertices,
                0,
                count(self.vertices.size()),
            );
            encoder.copy_buffer_to_buffer(
                &self.weights,
                0,
                &grown.weights,
                0,
                count(self.weights.size()),
            );
            std::mem::swap(&mut grown.vertices, &mut self.vertices);
            std::mem::swap(&mut grown.weights, &mut self.weights);
            // The skin stream comes along at the new capacity when the arena has one (made when
            // its first skinned mesh was placed).
            if let Some(old) = self.skin.take() {
                let stream = grown.ensure_skin(device);
                let size = old.size();
                encoder.copy_buffer_to_buffer(&old, 0, stream, 0, count(size));
                std::mem::swap(&mut self.skin, &mut grown.skin);
            }
        }
        // What this growth copied (tests read what a scene's uploads copied, `copied_bytes`).
        #[cfg(test)]
        COPIED.with(|c| {
            let (all, past) = c.get();
            c.set((
                all + copied,
                past + if capacity.0 > ARENA_COPY_LIMIT {
                    copied
                } else {
                    0
                },
            ))
        });
        self.capacity = capacity;
    }

    /// The vertices `first..` of the arena get `bytes` (whole vertices).
    pub fn write_vertices(&self, queue: &wgpu::Queue, first: u32, bytes: &[u8]) {
        if !bytes.is_empty() {
            queue.write_buffer(&self.vertices, u64::from(first) * self.stride, bytes);
        }
    }

    /// The layer weights of the vertices `first..` of the arena get `bytes` (eight u8 each).
    pub fn write_weights(&self, queue: &wgpu::Queue, first: u32, bytes: &[u8]) {
        if !bytes.is_empty() {
            queue.write_buffer(&self.weights, u64::from(first) * WEIGHT_BYTES, bytes);
        }
    }

    /// The indices `first..` of the arena get `bytes` (u32 each).
    pub fn write_indices(&self, queue: &wgpu::Queue, first: u32, bytes: &[u8]) {
        if !bytes.is_empty() {
            queue.write_buffer(&self.indices, u64::from(first) * 4, bytes);
        }
    }
}

fn arena_buffer(
    device: &wgpu::Device,
    label: &str,
    size: u64,
    usage: wgpu::BufferUsages,
) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size: size.max(4),
        usage: usage | wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    })
}

/// One buffer for all items' instances, handed out in ranges.
pub struct InstancePool {
    pub buffer: wgpu::Buffer,
    pub ranges: Ranges,
    /// Bumped whenever `buffer` is replaced (bind groups that hold it are made again).
    pub generation: u32,
}

impl InstancePool {
    pub fn new(device: &wgpu::Device, capacity: u32) -> Self {
        Self {
            buffer: pool_buffer(device, capacity),
            ranges: Ranges::new(capacity),
            generation: 0,
        }
    }

    /// A new, empty buffer of at least `needed` instances (every range is handed out again:
    /// the caller writes all its instances anew).
    pub fn grow(&mut self, device: &wgpu::Device, needed: u32) {
        let capacity = needed
            .saturating_mul(3)
            .div_ceil(2)
            .max(self.ranges.capacity.saturating_mul(2))
            .next_power_of_two();
        self.buffer = pool_buffer(device, capacity);
        self.ranges = Ranges::new(capacity);
        self.generation = self.generation.wrapping_add(1);
    }
}

/// One buffer for the joint palettes of every skinned item's instances (lib.rs
/// `Renderer::add_skinned_item`, `Item::palette`), read in the vertex stage (common.wgsl
/// `palettes`): a skinned instance's `m3.w` names the first of its matrices. Handed out in
/// ranges like [`InstancePool`]; each item holds its palettes on the CPU too, so when lib.rs
/// grows the buffer every range is handed out again and written anew.
pub struct PalettePool {
    pub buffer: wgpu::Buffer,
    pub ranges: Ranges,
}

impl PalettePool {
    /// The buffer for `capacity` matrices, and none handed out.
    pub fn new(device: &wgpu::Device, capacity: u32) -> Self {
        Self {
            buffer: device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("joint palettes"),
                size: u64::from(capacity.max(1)) * JOINT_BYTES,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }),
            ranges: Ranges::new(capacity),
        }
    }
}

fn pool_buffer(device: &wgpu::Device, capacity: u32) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("instance pool"),
        size: u64::from(capacity.max(1)) * INSTANCE_BYTES,
        usage: wgpu::BufferUsages::VERTEX
            | wgpu::BufferUsages::STORAGE
            | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

/// Instances per gather entry (one workgroup of 64 lanes): a batch gets an entry per 64 of its
/// instances, in order, and each entry copies its instances to the stream's next slots.
pub const BATCH: u32 = 64;

const GATHER_WGSL: &str = r#"
// The frame's batched instances, one workgroup of 64 lanes per entry b (lib.rs `GatherList`):
// out[idx[2] + s] = pool[p] as bits for the stream position s = idx[4 + 2b] + lane, with the
// material's row in m1.w and the entry's mesh in m2.w (scene.wgsl `model`). A frame whose
// instances do not fit one storage binding is gathered in several dispatches, each with its
// own range of `out` from the stream position `first` and its own `idx`: idx[2] is then the
// instances of the range before the dispatch's first (from which its entries count). idx:
// [entries, instances, skip, 0], then per entry (its first instance, its count), then per entry
// its mesh, then per instance its pool index, then per instance its material row.
@group(0) @binding(0) var<storage, read> pool: array<vec4<u32>>;
@group(0) @binding(1) var<storage, read> idx: array<u32>;
@group(0) @binding(2) var<storage, read_write> out: array<vec4<u32>>;

@compute @workgroup_size(64)
fn cs_gather(@builtin(workgroup_id) group: vec3<u32>, @builtin(local_invocation_index) lane: u32) {
    let b = group.x + group.y * 65535u;
    let batches = idx[0];
    if b >= batches {
        return;
    }
    let first = idx[4u + 2u * b];
    let n = idx[5u + 2u * b];
    if lane >= n {
        return;
    }
    let s = first + lane;
    let base = 4u + 3u * batches;
    let at = idx[base + s] * 4u;
    let o = (s + idx[2u]) * 4u;
    for (var k = 0u; k < 4u; k++) {
        out[o + k] = pool[at + k];
    }
    out[o + 1u].w = idx[base + idx[1] + s];
    out[o + 2u].w = idx[4u + 2u * batches + b];
}
"#;

/// A frame's gathered instances (`lib.rs` `plan_items`, `Batches::emit`): each one's index in
/// the pool and its material's row in the material table, at its position in the stream; and
/// per entry, in stream order, where its instances start in the stream, how many there are (at
/// most `BATCH`) and its mesh.
#[derive(Default)]
pub struct GatherList {
    pub indices: Vec<u32>,
    pub materials: Vec<u32>,
    /// (first in the stream, count, mesh id).
    pub batches: Vec<(u32, u32, u32)>,
}

impl GatherList {
    /// Closes the batch whose instances were appended since there were `start` in the stream:
    /// where they lie in the gathered buffer, which is where they lie in the stream (the gather
    /// copies each instance to the slot of its stream position). The gather copies one
    /// workgroup of `BATCH` lanes per entry, so the batch gets an entry per 64 of its
    /// instances, in order.
    pub fn batch(&mut self, start: u32, mesh: u32) -> std::ops::Range<u32> {
        let end = self.indices.len() as u32;
        for at in (start..end).step_by(BATCH as usize) {
            let count = (end - at).min(BATCH);
            self.batches.push((at, count, mesh));
        }
        start..end
    }

    /// The dispatches that gather the list when a binding of the gathered buffer holds `chunk`
    /// instances at most and starts at a multiple of `align` instances: the entries in stream
    /// order, whole for as long as they fit the binding; an entry that does not fit the rest of
    /// one is split at the binding's end, and its remainder is the next dispatch's. Every
    /// instance is in exactly one dispatch; none when there is nothing to gather.
    pub fn chunks(&self, chunk: u32, align: u32) -> Vec<Chunk> {
        // A dispatch copies at least one instance: its binding starts within the alignment
        // before its first, and holds at least the alignment's instances.
        let align = align.max(1);
        let chunk = chunk.max(align);
        let mut chunks = Vec::new();
        // The entry `at`, from its instance `skip` (the remainder of a split one).
        let (mut at, mut skip) = (0, 0);
        while let Some(&(first, _, _)) = self.batches.get(at) {
            let mut entries: Vec<(u32, u32, u32)> = Vec::new();
            let binding = (first + skip) / align * align;
            let limit = binding + chunk;
            while let Some(&(first, n, mesh)) = self.batches.get(at) {
                let from = first + skip;
                let take = (first + n).min(limit) - from;
                if take == 0 {
                    break;
                }
                debug_assert!(
                    entries.last().is_none_or(|e| e.0 + e.1 == from),
                    "the entries lie one after another"
                );
                entries.push((from, take, mesh));
                skip += take;
                if skip >= n {
                    at += 1;
                    skip = 0;
                }
                if from + take == limit {
                    break;
                }
            }
            debug_assert!(!entries.is_empty());
            chunks.push(Chunk {
                first: binding,
                entries,
            });
        }
        chunks
    }
}

/// One dispatch of a frame's gather (`GatherList::chunks`).
#[derive(Debug, PartialEq, Eq)]
pub struct Chunk {
    /// The first instance of the dispatch's binding, in the stream: a multiple of the offset
    /// alignment, so up to the alignment's instances before the first one copied.
    pub first: u32,
    /// (first in the stream, count, mesh id): at most `BATCH` instances each, together every
    /// instance of `start()..end()`, in order.
    pub entries: Vec<(u32, u32, u32)>,
}

impl Chunk {
    /// The first instance the dispatch copies.
    pub fn start(&self) -> u32 {
        self.entries[0].0
    }

    /// After the last instance the dispatch copies.
    pub fn end(&self) -> u32 {
        let &(first, n, _) = self.entries.last().expect("a dispatch copies instances");
        first + n
    }

    /// The instances the binding covers, from `first`.
    #[cfg(test)]
    pub fn len(&self) -> u32 {
        self.end() - self.first
    }
}

/// Workgroups along x before the dispatch wraps into y (the limit is 65,535 a dimension).
const ROW: u32 = 65_535;

/// The compute pass that copies a frame's batched instances out of the pool.
pub struct Gather {
    pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
    limits: GatherLimits,
    /// Per dispatch, one after another (`push_region`): `[entries, instances, skip, 0, ...]`.
    idx: wgpu::Buffer,
    idx_capacity: u32,
    /// The gathered instances, drawn as instance vertex buffer: more than one storage binding
    /// holds when a frame needs more than one dispatch.
    pub out: wgpu::Buffer,
    out_capacity: u32,
    /// The bind group of a frame that fits one binding, kept until a buffer changes (with the
    /// pool's generation it was made for).
    bind: Option<(u32, wgpu::BindGroup)>,
}

impl Gather {
    pub fn new(device: &wgpu::Device) -> Self {
        let storage = |binding, read_only| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Storage { read_only },
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("gather"),
            entries: &[storage(0, true), storage(1, true), storage(2, false)],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("gather"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("gather"),
            source: wgpu::ShaderSource::Wgsl(GATHER_WGSL.into()),
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("gather"),
            layout: Some(&pipeline_layout),
            module: &module,
            entry_point: Some("cs_gather"),
            compilation_options: Default::default(),
            cache: None,
        });
        let (idx_capacity, out_capacity) = (1024, 1024);
        Self {
            pipeline,
            layout,
            limits: GatherLimits::of(device),
            idx: idx_buffer(device, idx_capacity),
            idx_capacity,
            out: out_buffer(device, out_capacity),
            out_capacity,
            bind: None,
        }
    }

    /// Copies every instance of `list` out of the pool into `out`, at its stream position:
    /// one dispatch while the frame's instances fit one storage binding, else one per range of
    /// `out` that does (the entries split at the ranges' ends). Nothing when there is nothing
    /// to gather, and with a warning when not even `max_buffer_size` holds the frame (nothing
    /// is drawn gathered, rather than a validation error).
    pub fn run(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        pool: &InstancePool,
        list: &GatherList,
    ) {
        if list.batches.is_empty() {
            return;
        }
        let total = list.indices.len() as u32;
        let Some(out_capacity) = self.limits.out_capacity(total) else {
            eprintln!(
                "gather: {total} instances do not fit the device's largest buffer; nothing is gathered"
            );
            return;
        };
        let chunks = list.chunks(
            self.limits.binding_instances(),
            self.limits.align_instances(),
        );
        // The words of `idx`, one region per dispatch, each from a multiple of the offset
        // alignment (as a binding's offset must be).
        let align = (self.limits.offset_align / 4).max(1) as usize;
        let mut words: Vec<u32> = Vec::new();
        let mut regions = Vec::with_capacity(chunks.len());
        for chunk in &chunks {
            let (start, end) = (chunk.start() as usize, chunk.end() as usize);
            words.resize(words.len().div_ceil(align) * align, 0);
            let at = words.len();
            push_region(
                &mut words,
                &chunk.entries,
                &list.indices[start..end],
                &list.materials[start..end],
                chunk.start() - chunk.first,
            );
            regions.push((at, words.len()));
        }
        let Some(idx_capacity) = self.limits.idx_capacity(words.len() as u32) else {
            eprintln!(
                "gather: {} index words do not fit the device's largest buffer; nothing is gathered",
                words.len()
            );
            return;
        };
        if words.len() > self.idx_capacity as usize {
            self.idx_capacity = idx_capacity;
            self.idx = idx_buffer(device, idx_capacity);
            self.bind = None;
        }
        if total > self.out_capacity {
            self.out_capacity = out_capacity;
            self.out = out_buffer(device, out_capacity);
            self.bind = None;
        }
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        queue.write_buffer(&self.idx, 0, &bytes);
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("gather"),
            timestamp_writes: None,
        });
        pass.set_pipeline(&self.pipeline);
        if let ([chunk], [_]) = (chunks.as_slice(), regions.as_slice()) {
            // One dispatch: its bind group is kept from frame to frame until a buffer changes.
            if self
                .bind
                .as_ref()
                .is_none_or(|(g, _)| *g != pool.generation)
            {
                let bind = self.bind_group(
                    device,
                    pool,
                    whole(&self.idx, self.limits.binding),
                    whole(&self.out, self.limits.binding),
                );
                self.bind = Some((pool.generation, bind));
            }
            let Some((_, bind)) = &self.bind else { return };
            pass.set_bind_group(0, bind, &[]);
            dispatch(&mut pass, chunk.entries.len());
            return;
        }
        for (chunk, &(at, end)) in chunks.iter().zip(&regions) {
            let bind = self.bind_group(
                device,
                pool,
                at as u64 * 4..end as u64 * 4,
                u64::from(chunk.first) * INSTANCE_BYTES..u64::from(chunk.end()) * INSTANCE_BYTES,
            );
            pass.set_bind_group(0, &bind, &[]);
            dispatch(&mut pass, chunk.entries.len());
        }
    }

    /// The bind group of one dispatch: the pool, and `idx` and `out` over `idx` and `out`
    /// bytes (a whole buffer as far as one binding holds: `whole`).
    fn bind_group(
        &self,
        device: &wgpu::Device,
        pool: &InstancePool,
        idx: Range<u64>,
        out: Range<u64>,
    ) -> wgpu::BindGroup {
        fn entry(
            binding: u32,
            buffer: &wgpu::Buffer,
            range: Range<u64>,
        ) -> wgpu::BindGroupEntry<'_> {
            wgpu::BindGroupEntry {
                binding,
                resource: buffer
                    .slice(range)
                    .try_into()
                    .expect("a range of the buffer"),
            }
        }
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("gather"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: pool.buffer.as_entire_binding(),
                },
                entry(1, &self.idx, idx),
                entry(2, &self.out, out),
            ],
        })
    }
}

/// A buffer from its start, as far as one binding holds.
fn whole(buffer: &wgpu::Buffer, binding: u64) -> Range<u64> {
    0..buffer.size().min(binding)
}

/// One workgroup per entry, wrapped along y past what one dimension holds.
fn dispatch(pass: &mut wgpu::ComputePass, entries: usize) {
    let entries = entries as u32;
    pass.dispatch_workgroups(entries.min(ROW), entries.div_ceil(ROW), 1);
}

/// The words of one dispatch's `idx` (`GATHER_WGSL`): its entries, counted from the dispatch's
/// first instance; the pool index and the material row of every instance it copies; and the
/// instances of its binding before the first one.
fn push_region(
    words: &mut Vec<u32>,
    entries: &[(u32, u32, u32)],
    indices: &[u32],
    materials: &[u32],
    skip: u32,
) {
    let start = entries[0].0;
    words.extend_from_slice(&[entries.len() as u32, indices.len() as u32, skip, 0]);
    for &(first, n, _) in entries {
        words.extend_from_slice(&[first - start, n]);
    }
    words.extend(entries.iter().map(|&(_, _, mesh)| mesh));
    words.extend_from_slice(indices);
    words.extend_from_slice(materials);
}

fn idx_buffer(device: &wgpu::Device, capacity: u32) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("gather indices"),
        size: u64::from(capacity) * 4,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

fn out_buffer(device: &wgpu::Device, capacity: u32) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("gathered instances"),
        size: u64::from(capacity) * INSTANCE_BYTES,
        usage: wgpu::BufferUsages::VERTEX
            | wgpu::BufferUsages::STORAGE
            | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    })
}

/// What the device allows the gather's buffers, from its limits (`Gather`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GatherLimits {
    /// Bytes one storage binding covers at most.
    pub binding: u64,
    /// Bytes a buffer holds at most.
    pub buffer: u64,
    /// Bytes a binding's offset is a multiple of.
    pub offset_align: u32,
}

impl GatherLimits {
    pub fn of(device: &wgpu::Device) -> Self {
        let l = device.limits();
        Self {
            binding: l.max_storage_buffer_binding_size,
            buffer: l.max_buffer_size,
            offset_align: l.min_storage_buffer_offset_alignment,
        }
    }

    /// Instances one binding of the gathered buffer covers at most.
    pub fn binding_instances(&self) -> u32 {
        whole_instances(self.binding)
    }

    /// Instances the gathered buffer holds at most.
    pub fn buffer_instances(&self) -> u32 {
        whole_instances(self.buffer)
    }

    /// The instances a binding of the gathered buffer starts at a multiple of: the offset
    /// alignment, counted in instances (64 bytes each, so every instance is 4-byte aligned).
    pub fn align_instances(&self) -> u32 {
        let align = u64::from(self.offset_align);
        u32::try_from(align / gcd(align, INSTANCE_BYTES))
            .unwrap_or(1)
            .max(1)
    }

    /// The capacity the gathered buffer grows to for `needed` instances: the next power of
    /// two, never past what the buffer may hold; `None` when even `needed` do not fit it.
    pub fn out_capacity(&self, needed: u32) -> Option<u32> {
        let max = self.buffer_instances();
        (needed <= max).then(|| needed.next_power_of_two().min(max))
    }

    /// As `out_capacity`, for `needed` u32 words of the index buffer.
    pub fn idx_capacity(&self, needed: u32) -> Option<u32> {
        let max = u32::try_from(self.buffer / 4).unwrap_or(u32::MAX);
        (needed <= max).then(|| needed.next_power_of_two().min(max))
    }
}

/// The whole instances (of `INSTANCE_BYTES`) that fit `bytes`.
fn whole_instances(bytes: u64) -> u32 {
    u32::try_from(bytes / INSTANCE_BYTES).unwrap_or(u32::MAX)
}

fn gcd(a: u64, b: u64) -> u64 {
    if b == 0 { a } else { gcd(b, a % b) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_are_handed_out_once_and_reused() {
        let mut r = Ranges::new(100);
        let a = r.alloc(40).unwrap();
        let b = r.alloc(40).unwrap();
        assert_eq!((a, b), (0, 40));
        assert_eq!(r.alloc(30), None);
        assert_eq!(r.alloc(0), Some(0));
        r.release(a, 40);
        // The freed range is used again, split.
        assert_eq!(r.alloc(10), Some(0));
        assert_eq!(r.alloc(30), Some(10));
        assert_eq!(r.alloc(25), None);
        // Freeing the last range gives the end back, with free ranges just before it.
        r.release(10, 30);
        r.release(b, 40);
        assert_eq!(r.alloc(90), Some(10));
    }

    /// A freed range joins its free neighbours: what is handed out again never needs more room
    /// than what is free.
    #[test]
    fn freed_ranges_join_their_neighbours() {
        let mut r = Ranges::new(100);
        let a = r.alloc(30).unwrap();
        let b = r.alloc(30).unwrap();
        let c = r.alloc(30).unwrap();
        assert_eq!((a, b, c), (0, 30, 60));
        r.release(a, 30);
        r.release(c, 30);
        // Two free ranges of 30, with 30 handed out between them: nothing of 60 fits.
        assert_eq!(r.alloc(60), None);
        r.release(b, 30);
        assert_eq!(r.used(), 0, "everything given back to the start");
        assert_eq!(r.alloc(90), Some(0));
        // A replacement that needs more than its range: a new one elsewhere, then the old freed.
        r.release(0, 90);
        let a = r.alloc(40).unwrap();
        let b = r.alloc(50).unwrap();
        r.release(a, 40);
        assert!(!r.fits(60));
        r.release(b, 50);
        assert!(r.fits(60));
        assert_eq!(r.alloc(60), Some(0));
    }

    /// A mesh's vertices and indices share an arena; an arena full at its cap is left for a new
    /// one, and a freed range of an earlier arena is used first.
    #[test]
    fn mesh_ranges_keep_each_arena_for_a_mesh_s_vertices_and_indices() {
        let cap = [24u32, 36];
        let mut m = MeshRanges::default();
        assert!(m.alloc(24, 36).is_none(), "no arena yet");
        m.push();
        assert_eq!(m.grow(0, 24, 36, cap), Some((24, 36)));
        m.set_capacity(0, 24, 36);
        let a = m.alloc(24, 36).unwrap();
        assert_eq!(
            a,
            Placement {
                arena: 0,
                vertices: Span::new(0, 24),
                indices: Span::new(0, 36)
            }
        );
        assert!(m.alloc(1, 1).is_none(), "full");
        // Full at its cap: a second arena.
        assert_eq!(m.grow(0, 1, 1, cap), None);
        m.push();
        // A new arena is given the cap it may have.
        assert_eq!(m.grow(1, 1, 1, cap), Some((24, 36)));
        m.set_capacity(1, 1, 1);
        let b = m.alloc(1, 1).unwrap();
        assert_eq!(b.arena, 1);
        // A freed range of the first arena is used first, split, until its last elements go.
        m.release(&a);
        let c = m.alloc(20, 30).unwrap();
        assert_eq!(
            (c.arena, c.vertices, c.indices),
            (0, Span::new(0, 20), Span::new(0, 30))
        );
        let d = m.alloc(4, 6).unwrap();
        assert_eq!(
            (d.arena, d.vertices, d.indices),
            (0, Span::new(20, 4), Span::new(30, 6))
        );
        assert!(m.alloc(1, 1).is_none(), "all handed out again");
        assert_eq!(m.used(), 24 + 36 + 2);
        // Given back out of order, everything returns to the start.
        for p in [c, b, d] {
            m.release(&p);
        }
        assert_eq!(m.used(), 0);
        // Growth keeps the ranges: at least the floor, or twice the capacity, or just enough,
        // and never past the cap.
        let big = [1 << 20, 1 << 20];
        let a = m.alloc(10, 12).unwrap();
        assert_eq!(
            m.grow(0, 1 << 16, 1 << 16, [1 << 20, 45]),
            None,
            "the indices cannot"
        );
        assert_eq!(m.grow(0, 1 << 16, 1 << 16, big), Some((65546, 65548)));
        m.set_capacity(0, 65546, 65548);
        let b = m.alloc(1 << 16, 1 << 16).unwrap();
        assert_eq!(
            (a.vertices, a.indices, b.vertices.first, b.indices.first),
            (Span::new(0, 10), Span::new(0, 12), 10, 12)
        );
        assert_eq!(
            m.grow(0, 1 << 16, 1 << 16, big),
            Some((131092, 131096)),
            "twice"
        );
        assert_eq!(m.grow(0, 1 << 20, 10, big), None, "past the cap");
    }

    /// An arena grows by copy while the capacity it would grow to stays within `ARENA_COPY_LIMIT`
    /// (the whole old buffers are copied then); past it the full arena stays and a new one starts
    /// beside it with the larger of the mesh's need and the last one's capacity, so nothing moves
    /// and no arena is larger than the limit unless one mesh is. Full at a cap, a new arena
    /// starts as before. (Before: the one arena doubled past the limit.)
    #[test]
    fn an_arena_grows_by_copy_only_while_it_is_small() {
        let max = [1u32 << 26, 1 << 26];
        let mut m = MeshRanges::default();
        // No arena yet: the first starts at the floor, or the mesh's need.
        assert_eq!(
            m.growth(1000, 1500, max),
            Ok(Growth::New((ARENA_FLOOR, ARENA_FLOOR)))
        );
        assert_eq!(
            m.growth(1 << 22, 100, max),
            Ok(Growth::New((1 << 22, ARENA_FLOOR)))
        );
        m.push();
        m.set_capacity(0, ARENA_FLOOR, ARENA_FLOOR);
        let a = m.alloc(ARENA_FLOOR, ARENA_FLOOR).unwrap();
        // Within the limit: the last arena grows by copy, as before.
        assert_eq!(
            m.growth(10, 12, max),
            Ok(Growth::Copy((2 * ARENA_FLOOR, 2 * ARENA_FLOOR)))
        );
        m.set_capacity(0, 2 * ARENA_FLOOR, 2 * ARENA_FLOOR);
        // An arena of half the limit, full: the doubling to the limit is still a copy.
        let half = ARENA_COPY_LIMIT / 2;
        m.set_capacity(0, half, half);
        let full = m.alloc(half - ARENA_FLOOR, half - ARENA_FLOOR).unwrap();
        assert_eq!(
            m.growth(1, 1, max),
            Ok(Growth::Copy((ARENA_COPY_LIMIT, ARENA_COPY_LIMIT)))
        );
        m.set_capacity(0, ARENA_COPY_LIMIT, ARENA_COPY_LIMIT);
        let rest = m.alloc(half, half).unwrap();
        assert_eq!((rest.vertices.first, rest.indices.first), (half, half));
        assert!(m.alloc(1, 1).is_none(), "full at the limit");
        // Past the limit: a new arena with the last one's capacity, for a small mesh or a larger
        // one; the first stays as it is.
        assert_eq!(
            m.growth(1, 1, max),
            Ok(Growth::New((ARENA_COPY_LIMIT, ARENA_COPY_LIMIT)))
        );
        assert_eq!(
            m.growth(half, half / 2, max),
            Ok(Growth::New((ARENA_COPY_LIMIT, ARENA_COPY_LIMIT))),
            "the last one's capacity, not twice it"
        );
        assert_eq!(m.capacity(0), (ARENA_COPY_LIMIT, ARENA_COPY_LIMIT));
        m.push();
        m.set_capacity(1, ARENA_COPY_LIMIT, ARENA_COPY_LIMIT);
        let b = m.alloc(half, half).unwrap();
        assert_eq!(b.arena, 1, "the second arena's room");
        assert_eq!(
            (a.vertices.first, full.vertices.first),
            (0, ARENA_FLOOR),
            "nothing moved"
        );
        // The second one full too: a third of the same size.
        let c = m.alloc(half, half).unwrap();
        assert_eq!(c.arena, 1);
        assert!(m.alloc(1, 1).is_none(), "full at the limit");
        assert_eq!(
            m.growth(1, 1, max),
            Ok(Growth::New((ARENA_COPY_LIMIT, ARENA_COPY_LIMIT)))
        );
        assert_eq!(m.len(), 2, "growth says, it does not make");
    }

    /// A mesh larger than the limit gets one arena that fits it, and the arenas after it take
    /// its capacity; a mesh past the caps is refused; an arena full at a cap is left for a new
    /// one, and only the index side may need the growth.
    #[test]
    fn a_mesh_larger_than_the_limit_gets_one_arena_and_the_caps_hold() {
        let max = [1u32 << 26, 1 << 26];
        let big = 3 * ARENA_COPY_LIMIT;
        let mut m = MeshRanges::default();
        assert_eq!(m.growth(big, big / 2, max), Ok(Growth::New((big, big / 2))));
        m.push();
        m.set_capacity(0, big, big / 2);
        let p = m.alloc(big, big / 2).unwrap();
        assert_eq!(p.arena, 0, "one arena that fits it");
        // A small mesh after it: a new arena of its capacity, nothing copied.
        assert_eq!(m.growth(10, 10, max), Ok(Growth::New((big, big / 2))));
        // A mesh past the caps: refused, and nothing starts.
        assert!(m.growth(1 << 27, 1, max).is_err());
        assert!(m.growth(1, 1 << 27, max).is_err());
        assert_eq!(m.len(), 1);
        // The caps: a doubling to the cap is a copy; full at the cap, a new arena of the caps.
        let cap = [ARENA_COPY_LIMIT, ARENA_COPY_LIMIT / 2];
        let mut m = MeshRanges::default();
        m.push();
        m.set_capacity(0, cap[0] / 2, cap[1] / 2);
        m.alloc(cap[0] / 2, cap[1] / 2).unwrap();
        assert_eq!(m.growth(1, 1, cap), Ok(Growth::Copy((cap[0], cap[1]))));
        m.set_capacity(0, cap[0], cap[1]);
        m.alloc(cap[0] / 2, cap[1] / 2).unwrap();
        assert!(m.alloc(1, 1).is_none());
        assert_eq!(m.growth(1, 1, cap), Ok(Growth::New((cap[0], cap[1]))));
        assert_eq!(
            m.growth(cap[0] + 1, 1, cap),
            Err(format!(
                "a mesh of {} vertices and 1 indices is larger than the device's largest buffer",
                cap[0] + 1
            ))
        );
        // The vertices fit, the indices do not: the index side grows (by copy, within the limit),
        // the vertex capacity stays.
        let mut m = MeshRanges::default();
        m.push();
        m.set_capacity(0, ARENA_FLOOR, ARENA_FLOOR);
        m.alloc(1000, ARENA_FLOOR).unwrap();
        assert_eq!(
            m.growth(1000, 10, max),
            Ok(Growth::Copy((ARENA_FLOOR, 2 * ARENA_FLOOR)))
        );
    }

    /// A reserve starts arenas sized to the request, at the caps each (a request beyond them is
    /// split evenly over as many as they need), and none when the last arena's free room covers
    /// it in both: a second call counts the room the first one made, and what is handed out or
    /// freed counts against it.
    #[test]
    fn a_reserve_starts_arenas_sized_to_the_request_once() {
        let max = [1u64 << 26, 1 << 26];
        let mut m = MeshRanges::default();
        assert_eq!(m.reserve(0, 0, max), 0..0, "nothing asked of nothing");
        assert_eq!(m.free_room(), None);
        assert_eq!(m.reserve(3 << 20, 6 << 20, max), 0..1);
        assert_eq!(m.capacity(0), (3 << 20, 6 << 20));
        assert_eq!(m.free_room(), Some((3 << 20, 6 << 20)));
        assert_eq!(m.reserve(3 << 20, 6 << 20, max), 1..1, "the room is there");
        assert_eq!(m.reserve(1 << 20, 2 << 20, max), 1..1, "or more than asked");
        assert_eq!(
            m.reserve(3 << 20, (6 << 20) + 1, max),
            1..2,
            "short of indices"
        );
        assert_eq!(m.capacity(1), (3 << 20, (6 << 20) + 1));
        assert_eq!(m.len(), 2);
        // What is handed out counts against the room; a freed range is room, not more than the
        // tail.
        let mut m = MeshRanges::default();
        m.push();
        m.set_capacity(0, 1000, 2000);
        let a = m.alloc(400, 600).unwrap();
        let _b = m.alloc(100, 700).unwrap();
        assert_eq!(m.free_room(), Some((500, 700)));
        m.release(&a);
        assert_eq!(m.free_room(), Some((500, 700)));
        assert_eq!(m.reserve(500, 700, max), 1..1, "the room covers it exactly");
        assert_eq!(m.reserve(501, 700, max), 1..2, "short of vertices");
        assert_eq!(m.capacity(1), (501, 700));
        assert_eq!(
            m.reserve(501, 701, max),
            2..3,
            "the new arena is short of indices"
        );
        assert_eq!(m.capacity(2), (501, 701));
        // Beyond the caps: as many arenas as they need, the request split evenly.
        let caps = [4000u64, 4000];
        assert_eq!(m.reserve(10_000, 6000, caps), 3..6);
        assert_eq!(
            (3..6).map(|i| m.capacity(i)).collect::<Vec<_>>(),
            vec![(3334, 2000), (3333, 2000), (3333, 2000)]
        );
        assert_eq!(m.reserve(4000, 4000, caps), 6..7, "a cap exactly: one");
        assert_eq!(m.capacity(6), (4000, 4000));
        assert_eq!(m.reserve(8000, 4000, caps), 7..9, "two");
        // An absurd request (a host's overflow): bounded, the rest left to the growth.
        let arenas = m.reserve(u64::MAX, 0, caps);
        assert_eq!(arenas.len() as u64, RESERVE_ARENAS_MAX);
        assert_eq!(
            arenas
                .clone()
                .map(|i| u64::from(m.capacity(i).0))
                .sum::<u64>(),
            RESERVE_ARENAS_MAX * caps[0]
        );
        // The reserved arenas hand out like any other: a free range of an earlier one first.
        let p = m.alloc(3334, 2000).unwrap();
        assert_eq!(p.arena, 3);
        assert_eq!(m.alloc(1, 1).unwrap().arena, 0);
    }

    /// Replacing meshes thousands of times (the new range first, then the old one freed) leaves
    /// the high-water mark within twice the live data plus three meshes.
    #[test]
    fn fragmentation_stays_bounded_after_many_replacements() {
        let mut m = MeshRanges::default();
        m.push();
        m.set_capacity(0, 1 << 26, 1 << 26);
        let mut seed = 1u32;
        let mut next = |lo: u32, hi: u32| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            lo + seed % (hi - lo)
        };
        let mut live: Vec<Placement> = Vec::new();
        for _ in 0..2000 {
            let v = next(24, 4800);
            live.push(m.alloc(v, v / 2).unwrap());
        }
        let live_sum = |live: &[Placement]| {
            live.iter()
                .map(|p| p.vertices.len() + p.indices.len())
                .sum::<usize>()
        };
        for step in 0..20_000 {
            let i = next(0, live.len() as u32) as usize;
            let v = next(24, 4800);
            let n = m.alloc(v, v / 2).unwrap();
            m.release(&live[i]);
            live[i] = n;
            if step % 2000 == 1999 {
                assert!(
                    m.used() as usize <= live_sum(&live) * 2 + 4800 * 3,
                    "{} used for {} live (step {step})",
                    m.used(),
                    live_sum(&live)
                );
            }
        }
    }

    /// Three batches: one of three instances, one of seventy (two entries), one of one.
    fn three_batches() -> GatherList {
        let mut list = GatherList::default();
        let add = |list: &mut GatherList, mesh: u32, rows: &[u32]| {
            let start = list.indices.len() as u32;
            for (i, &row) in rows.iter().enumerate() {
                list.indices.push(100 + i as u32);
                list.materials.push(row);
            }
            list.batch(start, mesh)
        };
        assert_eq!(add(&mut list, 7, &[1, 1, 2]), 0..3);
        assert_eq!(add(&mut list, 9, &[3; 70]), 3..73);
        assert_eq!(add(&mut list, 7, &[4]), 73..74);
        assert_eq!(
            list.batches,
            vec![(0, 3, 7), (3, 64, 9), (67, 6, 9), (73, 1, 7)]
        );
        list
    }

    /// A batch keeps its place in the stream: its range is where its instances lie, the batch
    /// gets one entry per 64 of them (in order), and the frame's gathered buffer needs a slot
    /// per instance and none more.
    #[test]
    fn batches_keep_their_place_in_the_stream() {
        let list = three_batches();
        assert_eq!(list.indices.len(), 74);
    }

    /// A frame that fits one binding is one dispatch of every entry, whole. One that does not
    /// is split at the binding ends: an entry that straddles one is copied by both dispatches,
    /// every binding starts at a multiple of the alignment and holds at most a binding's
    /// instances, and every instance is copied exactly once.
    #[test]
    fn entries_split_at_the_binding_ends_and_every_instance_is_copied_once() {
        let list = three_batches();
        let whole = list.chunks(1000, 4);
        assert_eq!(whole.len(), 1, "one binding");
        assert_eq!((whole[0].first, whole[0].len()), (0, 74));
        assert_eq!(whole[0].entries, list.batches, "nothing split");
        // Six instances a binding, its first a multiple of four: the seventy instances of the
        // second batch are split over seventeen dispatches, the last of which also copies the
        // third batch.
        let chunks = list.chunks(6, 4);
        assert_eq!(chunks.len(), 18);
        assert_eq!(chunks[0].entries, vec![(0, 3, 7), (3, 3, 9)]);
        assert_eq!(chunks[1].entries, vec![(6, 4, 9)]);
        assert_eq!((chunks[1].first, chunks[1].len()), (4, 6));
        assert_eq!(chunks[16].entries, vec![(66, 1, 9), (67, 3, 9)]);
        assert_eq!((chunks[16].first, chunks[16].len()), (64, 6));
        assert_eq!(chunks[17].entries, vec![(70, 3, 9), (73, 1, 7)]);
        assert_eq!((chunks[17].first, chunks[17].len()), (68, 6));
        for (i, c) in chunks.iter().enumerate() {
            assert!(c.len() <= 6, "within one binding: {:?}", c);
            assert_eq!(c.first % 4, 0, "aligned");
            assert!(c.start() - c.first < 4, "the binding starts just before");
            assert!(c.entries.iter().all(|&(_, n, _)| n <= BATCH));
            if i > 0 {
                assert_eq!(c.start(), chunks[i - 1].end(), "nothing skipped or twice");
            }
        }
        assert_eq!((chunks[0].start(), chunks[17].end()), (0, 74));
        // Two instances a binding: every entry is split, the first one in the middle.
        let chunks = list.chunks(2, 1);
        assert_eq!(chunks.len(), 37);
        assert_eq!(chunks[0].entries, vec![(0, 2, 7)]);
        assert_eq!(chunks[1].entries, vec![(2, 1, 7), (3, 1, 9)]);
        assert!(
            chunks
                .iter()
                .enumerate()
                .all(|(i, c)| c.first == 2 * i as u32 && c.len() == 2)
        );
        // Nothing to gather: no dispatch.
        assert!(GatherList::default().chunks(128, 4).is_empty());
    }

    /// A binding starts at every instance the offset alignment allows (an instance is 64 bytes),
    /// and holds the whole instances that fit its bytes.
    #[test]
    fn a_binding_starts_where_the_offset_alignment_allows() {
        for (align, instances) in [(4, 1), (64, 1), (128, 2), (256, 4), (512, 8)] {
            let l = GatherLimits {
                binding: 128 << 20,
                buffer: 256 << 20,
                offset_align: align,
            };
            assert_eq!(l.align_instances(), instances, "{align}");
            assert_eq!(
                l.binding_instances(),
                2_097_152,
                "128 MiB of 64-byte instances"
            );
            assert_eq!(l.buffer_instances(), 4_194_304, "256 MiB");
        }
        // Bytes that do not make a whole instance are left out.
        let l = GatherLimits {
            binding: 100 * 64 + 63,
            buffer: 100 * 64 + 63,
            offset_align: 256,
        };
        assert_eq!((l.binding_instances(), l.buffer_instances()), (100, 100));
    }

    /// The buffers grow by powers of two, never past what one binding holds while the frame
    /// fits one, never past what the buffer may hold otherwise; `None` when the frame does not
    /// fit at all.
    #[test]
    fn capacities_grow_within_the_limits() {
        let l = GatherLimits {
            binding: 128 << 20,
            buffer: 256 << 20,
            offset_align: 256,
        };
        assert_eq!(l.out_capacity(1_500_000), Some(2_097_152), "one binding");
        assert_eq!(
            l.out_capacity(2_097_153),
            Some(4_194_304),
            "two, the buffer holds"
        );
        assert_eq!(l.out_capacity(4_194_305), None, "not even the buffer");
        assert_eq!(l.idx_capacity(11_000_068), Some(16_777_216));
        assert_eq!(l.idx_capacity(67_108_865), None);
        let odd = GatherLimits {
            binding: 100 << 20,
            buffer: 100 << 20,
            offset_align: 256,
        };
        // Not a power of two: the largest whole number of instances that fits.
        assert_eq!(odd.buffer_instances(), 1_638_400);
        assert_eq!(odd.out_capacity(1_600_000), Some(1_638_400));
        assert_eq!(odd.out_capacity(1_638_401), None);
    }

    /// 2.2 million instances in batches of one (40,000 meshes): a block of 64 slots per batch
    /// was 9 GB, far past a binding; in the stream they take 141 MB, more than one binding and
    /// within `max_buffer_size`: two bindings on WebGPU's limits, none past the limit.
    #[test]
    fn two_million_tiny_batches_stay_within_the_binding_limit() {
        let l = GatherLimits {
            binding: 128 << 20,
            buffer: 256 << 20,
            offset_align: 256,
        };
        let total = 2_200_000u32;
        assert!(
            u64::from(total) * u64::from(BATCH) * INSTANCE_BYTES > l.binding,
            "the blocks of 64 did not fit"
        );
        assert!(
            u64::from(total) * INSTANCE_BYTES > l.binding
                && u64::from(total) * INSTANCE_BYTES <= l.buffer,
            "the stream needs more than one binding, which the buffer holds"
        );
        let mut list = GatherList::default();
        for s in 0..total {
            list.indices.push(s);
            list.materials.push(s % 1000);
            list.batch(s, s % 40_000);
        }
        assert_eq!(list.batches.len(), total as usize);
        let (chunk, align) = (l.binding_instances(), l.align_instances());
        assert_eq!((chunk, align), (2_097_152, 4));
        let chunks = list.chunks(chunk, align);
        assert_eq!(chunks.len(), 2, "two bindings");
        assert_eq!((chunks[0].first, chunks[0].end()), (0, 2_097_152));
        assert_eq!((chunks[1].first, chunks[1].end()), (2_097_152, total));
        for c in &chunks {
            assert!(u64::from(c.len()) * INSTANCE_BYTES <= l.binding);
            // The dispatch's `idx`: its entries, and each instance's pool index and material.
            let words = 4 + 5 * u64::from(c.len());
            assert!(words * 4 <= l.binding);
        }
        // The gathered buffer: the next power of two, which is `max_buffer_size` exactly.
        assert_eq!(l.out_capacity(total), Some(4_194_304));
        assert_eq!(
            u64::from(l.out_capacity(total).unwrap()) * INSTANCE_BYTES,
            l.buffer
        );
        assert_eq!(
            l.out_capacity(total + 4_194_304 / 2),
            None,
            "more than the buffer"
        );
    }

    /// Every gathered instance lands in the slot its draw reads (its pool matrix, the
    /// material's row in m1.w, its batch's mesh in m2.w): in one dispatch while the frame fits
    /// a binding, in several when it does not, and in one again once the buffers have grown.
    /// The device's binding limit is 8 KiB, so wgpu itself refuses any binding past it.
    #[test]
    fn gathered_instances_land_in_their_slots_in_and_across_bindings() {
        let (device, queue) = pollster::block_on(crate::headless_device_with(wgpu::Limits {
            max_storage_buffer_binding_size: 8 << 10,
            ..wgpu::Limits::default()
        }))
        .expect("device");
        // A hundred instances in the pool, each with its index all over its words.
        let pool = InstancePool::new(&device, 100);
        let mut words = Vec::new();
        for i in 0..100u32 {
            words.extend_from_slice(&[
                i,
                0x1111_0000 | i,
                0x2222_0000 | i,
                0x3333_0000 | i,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                i * 3 + 1,
                i * 5 + 2,
                i * 7 + 3,
                0xFFFF_0000 | i,
            ]);
        }
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        queue.write_buffer(&pool.buffer, 0, &bytes);
        // A frame: `total` instances in batches of twelve sizes over 37 meshes.
        let frame = |total: u32| {
            let sizes = [1, 7, 64, 65, 3, 2, 33, 64, 1, 1, 1, 50];
            let mut list = GatherList::default();
            let (mut mesh_of, mut s) = (Vec::new(), 0);
            while s < total {
                let mesh = s % 37;
                let n = sizes[mesh as usize % sizes.len()].min(total - s);
                for _ in 0..n {
                    list.indices.push(s % 100);
                    list.materials.push((s * 7) % 211);
                    mesh_of.push(mesh);
                    s += 1;
                }
                list.batch(s - n, mesh);
            }
            (list, mesh_of)
        };
        let mut gather = Gather::new(&device);
        // The small frames fit one binding (128 instances); the large one needs several. Each
        // binding is checked by wgpu against the device's 8 KiB.
        let limits = GatherLimits::of(&device);
        assert_eq!(
            (limits.binding_instances(), limits.align_instances()),
            (128, 4)
        );
        for total in [100, 3000, 100] {
            let (list, mesh_of) = frame(total);
            let bindings = list
                .chunks(limits.binding_instances(), limits.align_instances())
                .len();
            assert_eq!(bindings > 1, total > 128, "{total} instances");
            let mut encoder = device.create_command_encoder(&Default::default());
            gather.run(&device, &queue, &mut encoder, &pool, &list);
            let read = device.create_buffer(&wgpu::BufferDescriptor {
                label: None,
                size: u64::from(total) * INSTANCE_BYTES,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            encoder.copy_buffer_to_buffer(
                &gather.out,
                0,
                &read,
                0,
                u64::from(total) * INSTANCE_BYTES,
            );
            queue.submit([encoder.finish()]);
            read.slice(..)
                .map_async(wgpu::MapMode::Read, |res| res.expect("map"));
            device
                .poll(wgpu::PollType::wait_indefinitely())
                .expect("poll");
            let bytes = read.slice(..).get_mapped_range().expect("mapped").to_vec();
            read.unmap();
            let got: Vec<u32> = bytes
                .chunks(4)
                .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
                .collect();
            for s in 0..total {
                let i = s % 100;
                let want = [
                    i,
                    0x1111_0000 | i,
                    0x2222_0000 | i,
                    0x3333_0000 | i,
                    0,
                    0,
                    0,
                    list.materials[s as usize],
                    0,
                    0,
                    0,
                    mesh_of[s as usize],
                    i * 3 + 1,
                    i * 5 + 2,
                    i * 7 + 3,
                    0xFFFF_0000 | i,
                ];
                let at = s as usize * 16;
                assert_eq!(&got[at..at + 16], &want[..], "slot {s}");
            }
        }
    }

    #[test]
    fn the_gather_shader_parses() {
        let module = naga::front::wgsl::parse_str(GATHER_WGSL)
            .unwrap_or_else(|e| panic!("{}", e.emit_to_string(GATHER_WGSL)));
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        )
        .validate(&module)
        .expect("valid");
    }
}
