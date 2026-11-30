//! Impostors (see impostor.wgsl): baking a plant into an atlas of views,
//! and the CPU twins of the shader's view choice and atlas layout.

use glam::{Mat4, Vec3};

use crate::{Bytes, SLOT};

/// A baked plant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ImpostorId(pub(crate) u32);

/// Texels per view.
pub const TILE: u32 = 256;
/// Alpha below which an impostor texel is cut.
pub(crate) const CUTOFF: f32 = 0.5;
const DILATE_PASSES: usize = 8;
const ALBEDO: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;
const NORMAL: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

/// Atlas layout for `views` ring views plus the top view: (columns, atlas
/// side in texels). Tile `k` sits at column k % columns, row k / columns.
pub fn atlas_layout(views: u32) -> (u32, u32) {
    atlas_layout_with(views, TILE)
}

/// `atlas_layout` with `tile` texels per view (`Quality::impostor_resolution`).
pub(crate) fn atlas_layout_with(views: u32, tile: u32) -> (u32, u32) {
    let tiles = views + 1;
    let cols = (tiles as f32).sqrt().ceil() as u32;
    (cols, cols * tile)
}

/// The views the shader blends for a model-space direction towards the
/// viewer: (ring view a, ring view b, blend a -> b, weight of the top view).
/// Ring view k looks from azimuth 2 pi k / views, direction (sin, 0, cos).
pub fn impostor_views(d: Vec3, views: u32) -> (u32, u32, f32, f32) {
    let n = views as f32;
    let a = d.x.atan2(d.z) / std::f32::consts::TAU;
    let f = (a + 1.0).fract() * n;
    let i0 = f.floor();
    let elevation = (d.y / d.length().max(1e-6)).clamp(-1.0, 1.0).asin();
    let t = ((elevation - 1.08) / (1.43 - 1.08)).clamp(0.0, 1.0);
    (
        i0 as u32 % views,
        (i0 as u32 + 1) % views,
        f - i0,
        t * t * (3.0 - 2.0 * t),
    )
}

/// Half-extents of the quads: the horizontal radius of the bounds (the
/// widest any azimuth sees them) and their half height; and the radius of
/// the bounding sphere (depth range).
pub(crate) fn extents((lo, hi): (Vec3, Vec3)) -> (f32, f32, f32) {
    let h = (hi - lo) * 0.5;
    (
        (h.x * h.x + h.z * h.z).sqrt().max(1e-3),
        h.y.max(1e-3),
        h.length().max(1e-3),
    )
}

/// The orthographic view-projection that bakes view `k` (`k == views`: from
/// above) of `bounds` in model space: ring views see the horizontal radius
/// by the half height, the top view the horizontal radius both ways, so
/// the quads hug the plant instead of its bounding sphere.
pub(crate) fn bake_matrix(bounds: (Vec3, Vec3), k: u32, views: u32) -> Mat4 {
    let centre = (bounds.0 + bounds.1) * 0.5;
    let (w, h, r) = extents(bounds);
    let h = if k == views { w } else { h };
    let proj = Mat4::orthographic_rh(-w, w, -h, h, 0.0, 4.0 * r);
    let view = if k == views {
        Mat4::look_at_rh(centre + Vec3::Y * 2.0 * r, centre, Vec3::NEG_Z)
    } else {
        let phi = std::f32::consts::TAU * k as f32 / views as f32;
        let d = Vec3::new(phi.sin(), 0.0, phi.cos());
        Mat4::look_at_rh(centre + d * 2.0 * r, centre, Vec3::Y)
    };
    proj * view
}

pub(crate) struct GpuImpostor {
    pub bind: wgpu::BindGroup,
    pub bytes: u64,
}

/// One part of the plant being baked (`Renderer::bake_list`): its arena's vertex and index
/// buffers, its index range and base vertex in them, its material's texture set, the instance
/// that carries the material's row, and whether its base map is bound.
pub(crate) struct BakePart<'a> {
    pub vertices: &'a wgpu::Buffer,
    pub indices: &'a wgpu::Buffer,
    pub mesh: crate::DrawMesh,
    pub material: &'a wgpu::BindGroup,
    pub identity: &'a wgpu::Buffer,
    pub has_base: bool,
}

/// Group 1 of the impostor pipelines: info, albedo, normal, sampler.
pub(crate) fn layout(device: &wgpu::Device) -> wgpu::BindGroupLayout {
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("impostor"),
        entries: &[
            crate::uniform_entry(20, wgpu::ShaderStages::VERTEX_FRAGMENT, None),
            crate::texture_entry(
                21,
                wgpu::TextureSampleType::Float { filterable: true },
                wgpu::TextureViewDimension::D2,
                false,
            ),
            crate::texture_entry(
                22,
                wgpu::TextureSampleType::Float { filterable: true },
                wgpu::TextureViewDimension::D2,
                false,
            ),
            crate::sampler_entry(23, wgpu::SamplerBindingType::Filtering),
        ],
    })
}

pub(crate) struct Baker {
    /// The bake of a part without and with a base map (`scene.wgsl` `BAKE_BASE`).
    bake: [wgpu::RenderPipeline; 2],
    dilate_layout: wgpu::BindGroupLayout,
    dilate: wgpu::RenderPipeline,
    sampler: wgpu::Sampler,
    /// Atlas pairs (albedo, normal, with mips) made ahead (`reserve`), by size: a texture's
    /// first use mid-load can stall a frame by up to 100 ms on an integrated GPU (the driver
    /// takes a new memory block), so they are made and touched before the plants come.
    pool: Vec<(u32, wgpu::Texture, wgpu::Texture)>,
    /// The bake's working targets (second albedo and normal for the dilation, depth), kept for
    /// the next bake of the same size.
    scratch: Option<(u32, wgpu::Texture, wgpu::Texture, wgpu::TextureView)>,
}

#[allow(clippy::too_many_arguments)]
fn two_targets(
    device: &wgpu::Device,
    label: &str,
    module: &wgpu::ShaderModule,
    vs: &str,
    fs: &str,
    layout: &wgpu::PipelineLayout,
    buffers: &[Option<wgpu::VertexBufferLayout>],
    depth: Option<wgpu::DepthStencilState>,
    constants: &[(&str, f64)],
) -> wgpu::RenderPipeline {
    let options = wgpu::PipelineCompilationOptions {
        constants,
        ..Default::default()
    };
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module,
            entry_point: Some(vs),
            compilation_options: options.clone(),
            buffers,
        },
        fragment: Some(wgpu::FragmentState {
            module,
            entry_point: Some(fs),
            compilation_options: options,
            targets: &[Some(ALBEDO.into()), Some(NORMAL.into())],
        }),
        primitive: Default::default(),
        depth_stencil: depth,
        multisample: Default::default(),
        multiview_mask: None,
        cache: None,
    })
}

impl Baker {
    pub fn new(
        device: &wgpu::Device,
        l: &crate::Layouts,
        scene: &wgpu::ShaderModule,
        dilate: &wgpu::ShaderModule,
    ) -> Self {
        let bake_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("impostor bake"),
            bind_group_layouts: &[None, Some(&l.material), Some(&l.cascade)],
            immediate_size: 0,
        });
        // The material comes from the instance drawn (`scene.wgsl` `load_instance_material`), so
        // whether the base map is sampled is the pipeline's, not a branch on it.
        let bake = [0.0, 1.0].map(|has_base| {
            two_targets(
                device,
                "impostor bake",
                scene,
                "vs_bake",
                "fs_bake",
                &bake_layout,
                &crate::vertex_layouts(false),
                // The bake's depth buffer is standard Z: an orthographic view of the impostor
                // (impostor.wgsl `vs_bake`), cleared to 1.0 and tested with `Less` below,
                // whatever the camera's depth buffer does.
                Some(crate::depth_state(
                    true,
                    wgpu::CompareFunction::Less,
                    Default::default(),
                )),
                &[("BAKE_BASE", has_base)],
            )
        });
        let unfilterable = wgpu::TextureSampleType::Float { filterable: false };
        let dilate_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("dilate"),
            entries: &[
                crate::texture_entry(0, unfilterable, wgpu::TextureViewDimension::D2, false),
                crate::texture_entry(1, unfilterable, wgpu::TextureViewDimension::D2, false),
            ],
        });
        let dilate_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("dilate"),
                bind_group_layouts: &[Some(&dilate_layout)],
                immediate_size: 0,
            });
        let dilate = two_targets(
            device,
            "dilate",
            dilate,
            "vs_fullscreen",
            "fs_dilate",
            &dilate_pipeline_layout,
            &[],
            None,
            &[],
        );
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("impostor"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Linear,
            ..Default::default()
        });
        Self {
            bake,
            dilate_layout,
            dilate,
            sampler,
            pool: Vec::new(),
            scratch: None,
        }
    }

    fn atlas(
        device: &wgpu::Device,
        size: u32,
        label: &str,
        format: wgpu::TextureFormat,
        mips: u32,
    ) -> wgpu::Texture {
        device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d {
                width: size,
                height: size,
                depth_or_array_layers: 1,
            },
            mip_level_count: mips,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        })
    }

    fn scratch_set(
        device: &wgpu::Device,
        size: u32,
    ) -> (u32, wgpu::Texture, wgpu::Texture, wgpu::TextureView) {
        let depth = device
            .create_texture(&wgpu::TextureDescriptor {
                label: Some("impostor depth"),
                size: wgpu::Extent3d {
                    width: size,
                    height: size,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: crate::DEPTH,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            })
            .create_view(&Default::default());
        (
            size,
            Self::atlas(device, size, "impostor albedo scratch", ALBEDO, 1),
            Self::atlas(device, size, "impostor normal scratch", NORMAL, 1),
            depth,
        )
    }

    /// Makes `count` atlas pairs for `views` views of `tile` pixels, and the working targets,
    /// and touches each once (a clear), so bakes during a load take them without a stall.
    /// Replaces a pool of another size.
    pub fn reserve(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        views: u32,
        tile: u32,
        count: usize,
    ) {
        let (_, size) = atlas_layout_with(views, tile);
        self.pool.retain(|p| p.0 == size);
        if self.scratch.as_ref().is_none_or(|s| s.0 != size) {
            self.scratch = Some(Self::scratch_set(device, size));
        }
        let mips = crate::texture::mip_count(size, size);
        let mut fresh = Vec::new();
        while self.pool.len() + fresh.len() < count {
            fresh.push((
                size,
                Self::atlas(device, size, "impostor albedo", ALBEDO, mips),
                Self::atlas(device, size, "impostor normal", NORMAL, mips),
            ));
        }
        let mut encoder = device.create_command_encoder(&Default::default());
        let mut touch = |t: &wgpu::Texture| {
            let view = level0(t);
            encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("impostor reserve"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
        };
        for (_, a, n) in &fresh {
            touch(a);
            touch(n);
        }
        if let Some((_, a, n, _)) = &self.scratch {
            touch(a);
            touch(n);
        }
        queue.submit([encoder.finish()]);
        self.pool.extend(fresh);
    }

    /// The first part of a bake spread over frames: the atlas, its working targets and the
    /// views' matrices; nothing is drawn yet.
    pub fn begin(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        l: &crate::Layouts,
        bounds: (Vec3, Vec3),
        views: u32,
        tile: u32,
    ) -> BakeState {
        let (cols, size) = atlas_layout_with(views, tile);
        let mips = crate::texture::mip_count(size, size);
        let (atlas_albedo, atlas_normal) = match self.pool.iter().position(|p| p.0 == size) {
            Some(i) => {
                let (_, a, n) = self.pool.swap_remove(i);
                (a, n)
            }
            None => (
                Self::atlas(device, size, "impostor albedo", ALBEDO, mips),
                Self::atlas(device, size, "impostor normal", NORMAL, mips),
            ),
        };
        let (_, scratch_albedo, scratch_normal, depth) = match self.scratch.take() {
            Some(s) if s.0 == size => s,
            _ => Self::scratch_set(device, size),
        };
        let albedo = [atlas_albedo, scratch_albedo];
        let normal = [atlas_normal, scratch_normal];
        // One view-projection per tile, in dynamic uniform slots.
        let count = views + 1;
        let matrices = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("impostor views"),
            size: SLOT * count as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut slots = vec![0u8; (SLOT * count as u64) as usize];
        for k in 0..count {
            let mut b = Bytes::default();
            b.floats(&bake_matrix(bounds, k, views).to_cols_array());
            b.floats(&[0.0; 4]);
            let at = (k as u64 * SLOT) as usize;
            slots[at..at + b.0.len()].copy_from_slice(&b.0);
        }
        queue.write_buffer(&matrices, 0, &slots);
        let matrix_bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("impostor views"),
            layout: &l.cascade,
            entries: &[wgpu::BindGroupEntry {
                binding: 1,
                resource: crate::slot_binding(&matrices, crate::CASCADE_SIZE),
            }],
        });
        BakeState {
            bounds,
            views,
            cols,
            tile,
            size,
            albedo,
            normal,
            depth,
            matrix_bind,
            next: 0,
        }
    }

    /// Draws the next `count` views (the ring, then the one from above) into the atlas, and
    /// submits them. The first call clears the atlas.
    pub fn render(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        state: &mut BakeState,
        parts: &[BakePart<'_>],
        count: u32,
    ) {
        let total = state.views + 1;
        let (from, to) = (state.next, (state.next + count).min(total));
        if from >= to {
            return;
        }
        let load = if from == 0 {
            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
        } else {
            wgpu::LoadOp::Load
        };
        let mut encoder = device.create_command_encoder(&Default::default());
        {
            let (a, n) = (level0(&state.albedo[0]), level0(&state.normal[0]));
            let attach = |view| {
                Some(wgpu::RenderPassColorAttachment {
                    view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load,
                        store: wgpu::StoreOp::Store,
                    },
                })
            };
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("impostor bake"),
                color_attachments: &[attach(&a), attach(&n)],
                // Standard Z (cleared to 1.0): the orthographic bake, not the camera's buffer.
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &state.depth,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(1.0),
                        store: wgpu::StoreOp::Discard,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&self.bake[0]);
            let tile = state.tile;
            for k in from..to {
                let (x, y) = ((k % state.cols) * tile, (k / state.cols) * tile);
                pass.set_viewport(x as f32, y as f32, tile as f32, tile as f32, 0.0, 1.0);
                pass.set_bind_group(2, &state.matrix_bind, &[(k as u64 * SLOT) as u32]);
                for part in parts {
                    pass.set_pipeline(&self.bake[part.has_base as usize]);
                    pass.set_vertex_buffer(1, part.identity.slice(..));
                    pass.set_bind_group(1, part.material, &[]);
                    pass.set_vertex_buffer(0, part.vertices.slice(..));
                    pass.set_index_buffer(part.indices.slice(..), wgpu::IndexFormat::Uint32);
                    pass.draw_indexed(part.mesh.range.range(), part.mesh.base_vertex, 0..1);
                }
            }
        }
        queue.submit([encoder.finish()]);
        state.next = to;
    }

    /// Whether every view of `state` is drawn (then `finish`).
    pub fn drawn(state: &BakeState) -> bool {
        state.next > state.views
    }

    /// The last part: dilation, mips and the impostor's bindings.
    pub fn finish(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        l: &crate::Layouts,
        mipmapper: &crate::texture::Mipmapper,
        state: BakeState,
    ) -> GpuImpostor {
        let BakeState {
            bounds,
            views,
            cols,
            size,
            albedo,
            normal,
            depth,
            ..
        } = state;
        let centre = (bounds.0 + bounds.1) * 0.5;
        let (half_w, half_h, _) = extents(bounds);
        let mut encoder = device.create_command_encoder(&Default::default());
        // Dilate, ping-pong, ending in the mipmapped pair.
        for i in 0..DILATE_PASSES {
            let (src, dst) = if i % 2 == 0 { (0, 1) } else { (1, 0) };
            let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("dilate"),
                layout: &self.dilate_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&level0(&albedo[src])),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(&level0(&normal[src])),
                    },
                ],
            });
            let (a, n) = (level0(&albedo[dst]), level0(&normal[dst]));
            let attach = |view| {
                Some(wgpu::RenderPassColorAttachment {
                    view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })
            };
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("dilate"),
                color_attachments: &[attach(&a), attach(&n)],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&self.dilate);
            pass.set_bind_group(0, &bind, &[]);
            pass.draw(0..3, 0..1);
        }
        mipmapper.generate(device, &mut encoder, &albedo[0], false);
        mipmapper.generate(device, &mut encoder, &normal[0], true);
        queue.submit([encoder.finish()]);
        let [albedo0, albedo1] = albedo;
        let [normal0, normal1] = normal;
        self.scratch = Some((size, albedo1, normal1, depth));
        let info = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("impostor info"),
            size: 48,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        queue.write_buffer(
            &info,
            0,
            &crate::f32_bytes(&[
                centre.x,
                centre.y,
                centre.z,
                half_w,
                views as f32,
                cols as f32,
                1.0 / cols as f32,
                CUTOFF,
                half_w,
                half_h,
                0.0,
                0.0,
            ]),
        );
        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("impostor"),
            layout: &l.impostor,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 20,
                    resource: info.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 21,
                    resource: wgpu::BindingResource::TextureView(
                        &albedo0.create_view(&Default::default()),
                    ),
                },
                wgpu::BindGroupEntry {
                    binding: 22,
                    resource: wgpu::BindingResource::TextureView(
                        &normal0.create_view(&Default::default()),
                    ),
                },
                wgpu::BindGroupEntry {
                    binding: 23,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
            ],
        });
        GpuImpostor {
            bind,
            bytes: 2 * crate::texture::mip_bytes(size, size, 4),
        }
    }
}

/// A bake spread over frames (`Baker::begin`, `render`, `finish`).
pub struct BakeState {
    bounds: (Vec3, Vec3),
    views: u32,
    cols: u32,
    tile: u32,
    size: u32,
    albedo: [wgpu::Texture; 2],
    normal: [wgpu::Texture; 2],
    depth: wgpu::TextureView,
    matrix_bind: wgpu::BindGroup,
    /// The next view to draw.
    next: u32,
}

fn level0(t: &wgpu::Texture) -> wgpu::TextureView {
    t.create_view(&wgpu::TextureViewDescriptor {
        base_mip_level: 0,
        mip_level_count: Some(1),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atlas_holds_every_view() {
        assert_eq!(atlas_layout(8), (3, 768));
        assert_eq!(atlas_layout(12), (4, 1024));
        for views in [8, 12, 15] {
            let (cols, size) = atlas_layout(views);
            assert!(cols * cols > views, "{views} views and the top fit");
            assert_eq!(size, cols * TILE);
        }
    }

    #[test]
    fn view_choice_follows_the_viewer() {
        // Straight along ring view 3 of 12 (azimuth 90 degrees: +X).
        let (a, b, t, top) = impostor_views(Vec3::X, 12);
        assert_eq!((a, b), (3, 4));
        assert!(t.abs() < 1e-4 && top == 0.0);
        // Half-way between views 11 and 0 wraps around.
        let half = -std::f32::consts::TAU / 24.0;
        let (a, b, t, _) = impostor_views(Vec3::new(half.sin(), 0.0, half.cos()), 12);
        assert_eq!((a, b), (11, 0));
        assert!((t - 0.5).abs() < 1e-3, "{t}");
        // From above the top view takes over; from 30 degrees not yet.
        assert!(impostor_views(Vec3::new(0.0, 1.0, 0.01), 12).3 > 0.99);
        let low = Vec3::new(0.0, 30f32.to_radians().sin(), 30f32.to_radians().cos());
        assert_eq!(impostor_views(low, 12).3, 0.0);
        // The bake looks at the plant from the same azimuth.
        let m = bake_matrix((Vec3::splat(-1.0), Vec3::ONE), 3, 12);
        let p = m.project_point3(Vec3::X * 0.5);
        assert!(
            p.x.abs() < 1e-5 && p.z < 0.5,
            "+X is nearest the view-3 camera: {p}"
        );
    }
}
