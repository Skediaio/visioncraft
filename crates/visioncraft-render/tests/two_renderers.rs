//! Two renderers in one process, one after another. The v8 worker's terrain detail tests
//! (2026-11-28) saw a second renderer on the same device draw a terrain's maps flat and
//! suspected a process-wide cache. The render crate has none (its only `static` is
//! `headless_device`'s instance mutex): every renderer owns its textures, meshes and materials,
//! and a `TextureId` is an index into one renderer's textures (`Renderer::add_texture`). An id
//! of the first renderer means something else to the second, or nothing, and a map that does not
//! resolve draws as the placeholder, white: flat. Here every renderer uploads its own map and
//! each draws it, while an earlier one lives and after it is gone; given the first's ids, a
//! renderer without textures of its own draws the placeholders, as the earlier test did.

use std::sync::OnceLock;

use glam::{Mat4, Vec2, Vec3};
use visioncraft_render::demo::{self, Camera, Image, MeshData};
use visioncraft_render::{
    ColorSpace, Material, Quality, Renderer, TerrainLayer, TextureId, headless_device,
};

const W: u32 = 480;
const H: u32 = 270;
/// The near ground of the pictures, clear of the horizon: columns 16.., rows 150..
const GROUND: (u32, u32, u32, u32) = (16, 150, W - 16, H - 8);

fn gpu() -> &'static (wgpu::Device, wgpu::Queue) {
    static GPU: OnceLock<(wgpu::Device, wgpu::Queue)> = OnceLock::new();
    GPU.get_or_init(|| {
        pollster::block_on(headless_device()).expect("headless wgpu device (no adapter?)")
    })
}

fn renderer() -> Renderer {
    let (device, queue) = gpu();
    let mut r = Renderer::new(device, queue, wgpu::TextureFormat::Rgba8UnormSrgb);
    r.resize(W, H);
    r.set_quality(Quality::HIGH);
    r
}

fn capture_any(r: &mut Renderer) {
    let (device, queue) = gpu();
    let mut encoder = device.create_command_encoder(&Default::default());
    r.render(&mut encoder);
    queue.submit([encoder.finish()]);
    device
        .poll(wgpu::PollType::wait_indefinitely())
        .expect("poll");
}

/// Renders one frame and reads the output back as tightly packed RGBA8.
fn capture(r: &mut Renderer) -> Vec<u8> {
    let (device, queue) = gpu();
    let mut encoder = device.create_command_encoder(&Default::default());
    r.render(&mut encoder);
    let stride = (W * 4).next_multiple_of(256);
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: (stride * H) as u64,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    encoder.copy_texture_to_buffer(
        r.output_texture().as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(stride),
                rows_per_image: Some(H),
            },
        },
        wgpu::Extent3d {
            width: W,
            height: H,
            depth_or_array_layers: 1,
        },
    );
    queue.submit([encoder.finish()]);
    buffer
        .slice(..)
        .map_async(wgpu::MapMode::Read, |res| res.expect("map"));
    device
        .poll(wgpu::PollType::wait_indefinitely())
        .expect("poll");
    buffer
        .slice(..)
        .get_mapped_range()
        .expect("mapped range")
        .chunks(stride as usize)
        .flat_map(|row| &row[..(W * 4) as usize])
        .copied()
        .collect()
}

/// A checkerboard of 64 x 64 cells (8 texels each), light and dark grey.
fn checker() -> Image {
    let mut rgba = Vec::with_capacity(512 * 512 * 4);
    for y in 0..512 {
        for x in 0..512 {
            let c = if (x / 8 + y / 8) % 2 == 0 { 210 } else { 60 };
            rgba.extend([c, c, c, 255]);
        }
    }
    Image {
        width: 512,
        height: 512,
        rgba,
    }
}

/// The checker uploaded into `r`: a map of its own.
fn own(r: &mut Renderer) -> Option<TextureId> {
    Some(checker().upload(r, ColorSpace::Srgb, true))
}

type Scene = fn(&mut Renderer, Option<TextureId>) -> Camera;

fn camera() -> Camera {
    demo::camera(
        Vec3::new(0.0, 2.2, 6.0),
        Vec3::new(0.0, 0.0, 0.0),
        W as f32 / H as f32,
    )
}

fn finish(r: &mut Renderer) {
    r.set_sun(&demo::noon_sun());
    r.set_exposure(14.0);
}

/// 80 x 80 m of ground as one box whose top carries `texture` through a material.
fn quad(r: &mut Renderer, texture: Option<TextureId>) -> Camera {
    let mut ground = MeshData::default();
    ground.add_box(Vec3::new(-40.0, -0.1, -40.0), Vec3::new(40.0, 0.0, 40.0));
    let mesh = r.add_mesh(&ground.mesh()).expect("ground");
    let mat = r.add_material(&Material {
        base_color: [1.0; 4],
        roughness: 0.9,
        variation: 0.0,
        base_color_map: texture,
        ..Material::default()
    });
    r.add_item(mesh, mat, &[Mat4::IDENTITY]);
    finish(r);
    camera()
}

/// 80 x 80 m of flat terrain whose one layer's colour map is `texture`, once over the whole
/// ground (as the quad's): cells of 1.25 m.
fn terrain(r: &mut Renderer, texture: Option<TextureId>) -> Camera {
    let data = demo::terrain_chunk(
        Vec2::new(-40.0, -40.0),
        160,
        0.5,
        1,
        &|_, _| 0.0,
        &|_, _, _| [255, 0, 0, 0, 0, 0, 0, 0],
    );
    let mesh = r.add_terrain_chunk(&data.chunk()).expect("terrain chunk");
    let mat = r.add_material(&Material::default());
    r.add_item(mesh, mat, &[Mat4::IDENTITY]);
    r.set_terrain_layers(&[TerrainLayer {
        base_color_map: texture,
        base_color: [1.0; 4],
        scale_m: 80.0,
        variation: 0.0,
        ..TerrainLayer::default()
    }])
    .expect("terrain layers");
    finish(r);
    camera()
}

/// A fresh renderer draws `scene` with the map `upload` gives it: the third frame, settled as
/// the reference tests are. Returns the renderer (kept alive by the caller), the picture and
/// the map's id.
fn settled(
    scene: Scene,
    upload: impl FnOnce(&mut Renderer) -> Option<TextureId>,
) -> (Renderer, Vec<u8>, Option<TextureId>) {
    let mut r = renderer();
    let texture = upload(&mut r);
    let (view, proj, eye) = scene(&mut r, texture);
    r.set_camera(view, proj, eye);
    for _ in 0..2 {
        capture_any(&mut r);
    }
    let px = capture(&mut r);
    (r, px, texture)
}

fn luminance(p: &[u8]) -> f32 {
    0.2126 * p[0] as f32 + 0.7152 * p[1] as f32 + 0.0722 * p[2] as f32
}

/// Of the ground rectangle, the pixels a quarter under and a quarter over its mean luminance,
/// and the rectangle's size: a checkered ground has many of both, an evenly lit flat one (the
/// white placeholder, or a material's plain colour) none.
fn dark_light(px: &[u8]) -> (usize, usize, usize) {
    let (mut sum, mut n) = (0.0, 0usize);
    for y in GROUND.1..GROUND.3 {
        for x in GROUND.0..GROUND.2 {
            sum += luminance(&px[((y * W + x) * 4) as usize..]);
            n += 1;
        }
    }
    let mean = sum / n as f32;
    let mut dark = 0;
    let mut light = 0;
    for y in GROUND.1..GROUND.3 {
        for x in GROUND.0..GROUND.2 {
            let l = luminance(&px[((y * W + x) * 4) as usize..]);
            dark += (l < mean * 0.75) as usize;
            light += (l > mean * 1.25) as usize;
        }
    }
    (dark, light, n)
}

/// The colour bytes of `a` and `b` that differ, and by how much at most.
fn delta(a: &[u8], b: &[u8]) -> (usize, u8) {
    let mut bytes = 0;
    let mut worst = 0;
    for (x, y) in a.as_chunks::<4>().0.iter().zip(b.as_chunks::<4>().0.iter()) {
        for c in 0..3 {
            let d = x[c].abs_diff(y[c]);
            bytes += usize::from(d != 0);
            worst = worst.max(d);
        }
    }
    (bytes, worst)
}

/// Every renderer of one process draws the textures it uploaded: the second while the first
/// still lives, and a third after the first is gone, for a material's map and for a terrain
/// layer's. The first's id in a renderer without textures of its own draws the placeholder.
#[test]
fn a_second_renderer_draws_its_own_textures() {
    let scenes: [(&str, Scene); 2] = [
        ("a material's map on a quad", quad),
        ("a terrain layer's map", terrain),
    ];
    for (name, scene) in scenes {
        // The first keeps its textures while the second draws.
        let (first, a, id) = settled(scene, own);
        let (_second, b, _) = settled(scene, own);
        // A third after the first is gone.
        drop(first);
        let (_third, c, _) = settled(scene, own);
        for (which, px) in [("first", &a), ("second", &b), ("third", &c)] {
            let (dark, light, n) = dark_light(px);
            eprintln!("{name}, {which}: {dark} dark and {light} light of {n} ground pixels");
            assert!(
                dark > n / 10 && light > n / 10,
                "{name}: the {which} renderer drew no texture: {dark} dark and {light} light \
                 of {n} ground pixels"
            );
        }
        let (ab, ab_worst) = delta(&a, &b);
        let (bc, bc_worst) = delta(&b, &c);
        eprintln!(
            "{name}: first-second {ab} colour bytes differ (at most {ab_worst}); \
             second-third {bc} (at most {bc_worst})"
        );
        assert_eq!(
            ab, 0,
            "{name}: the second renderer's picture differs from the first"
        );
        assert_eq!(
            bc, 0,
            "{name}: the third renderer's picture differs from the second"
        );
        // What the earlier test met: the first's id in a renderer with no texture of its own
        // does not resolve, and the ground is the white placeholder.
        let (_stranger, flat, _) = settled(scene, |_| id);
        let (dark, light, n) = dark_light(&flat);
        eprintln!("{name}, a foreign id: {dark} dark and {light} light of {n} ground pixels");
        assert_eq!(
            (dark, light),
            (0, 0),
            "{name}: a foreign id drew a texture: {dark} dark and {light} light of {n} ground \
             pixels"
        );
    }
}
