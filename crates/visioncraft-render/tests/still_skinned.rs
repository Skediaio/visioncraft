//! A still or a photo with a skinned item at another quality than the live view's (GameCraft,
//! 2026-12-01). A still is always HIGH and a photo takes the quality it is given; where that is
//! not the live one, the picture's own pipelines stand in for the live ones. The skinned twins
//! did not: the item drew in the picture's pass with the live view's pipelines, and with MSAA
//! on the picture and off on the live view wgpu refused every skinned draw (`Incompatible
//! sample count`), so nothing of the item drew. Runs on any adapter, a software one too: every
//! picture compared comes from the same device.

use glam::{Mat4, Vec3};
use visioncraft_render::demo::{self, Camera, MeshData};
use visioncraft_render::{
    ItemId, Lens, Material, Mesh, MeshSkin, Quality, Renderer, Sun, headless_device,
};

const W: u32 = 96;
const H: u32 = 64;

/// How far joint 1 lifts the box (m).
const LIFT: f32 = 0.5;

/// A photo's samples: the picture's pipelines are kept from sample to sample.
const SAMPLES: u32 = 4;

fn device() -> (wgpu::Device, wgpu::Queue) {
    pollster::block_on(headless_device()).expect("headless wgpu device (no adapter?)")
}

/// A camera 2.6 m from the box that has it in the middle of the picture once lifted.
fn camera() -> Camera {
    demo::camera(
        Vec3::new(0.5, 1.4, -2.6),
        Vec3::new(0.0, 0.4 + LIFT, 0.0),
        W as f32 / H as f32,
    )
}

/// A renderer live at `quality` with one skinned item: a 0.8 m box on the origin, every vertex
/// moved by joint 1 alone (joint 0 is never used), over the sky (no ground), in the sun at 45
/// degrees from azimuth 200.
fn scene(device: &wgpu::Device, queue: &wgpu::Queue, quality: Quality) -> (Renderer, ItemId) {
    let mut r = Renderer::with_quality(device, queue, wgpu::TextureFormat::Rgba8UnormSrgb, quality);
    r.resize(W, H);
    r.set_ground(None);
    let (view, proj, eye) = camera();
    r.set_camera(view, proj, eye);
    r.set_sun(&Sun::from_angles(200.0, 45.0));
    let mut m = MeshData::default();
    m.add_box(Vec3::new(-0.4, 0.0, -0.4), Vec3::new(0.4, 0.8, 0.4));
    let vertices = m.positions.len();
    let mesh = r
        .add_mesh(&Mesh {
            skin: Some(MeshSkin {
                palette: 2,
                joints: &vec![[1, 0, 0, 0]; vertices],
                weights: &vec![[1.0, 0.0, 0.0, 0.0]; vertices],
            }),
            wind: None,
            ..m.mesh()
        })
        .expect("skinned mesh");
    let material = r.add_material(&Material {
        base_color: [0.9, 0.25, 0.1, 1.0],
        roughness: 0.8,
        ..Default::default()
    });
    let item = r
        .add_skinned_item(mesh, material, &[Mat4::IDENTITY])
        .expect("skinned item");
    (r, item)
}

/// The palette that lifts the box.
fn lifted() -> Vec<Mat4> {
    vec![
        Mat4::IDENTITY,
        Mat4::from_translation(Vec3::new(0.0, LIFT, 0.0)),
    ]
}

/// One still at HIGH (`render_still`'s quality), read back; a validation error it caught
/// comes back as `Err`.
fn still(r: &mut Renderer, camera: Camera) -> Result<Vec<u8>, String> {
    let (view, proj, eye) = camera;
    r.render_still(W, H, view, proj, eye)?.wait()
}

/// A photo of `SAMPLES` samples at HIGH through a pinhole, read back.
fn photo(r: &mut Renderer, camera: Camera) -> Result<Vec<u8>, String> {
    let mut p = r.photo_begin(W, H, Quality::HIGH, camera, Lens::SHARP)?;
    while p.done < SAMPLES {
        if !r.photo_sample(&mut p)? {
            r.wait_gpu()?;
        }
    }
    r.photo_finish(p)?.wait()
}

/// A live frame of `r`, submitted and waited for: what follows a still in a window.
fn live_frame(r: &mut Renderer, device: &wgpu::Device, queue: &wgpu::Queue) {
    let mut encoder = device.create_command_encoder(&Default::default());
    r.render(&mut encoder);
    queue.submit([encoder.finish()]);
    device
        .poll(wgpu::PollType::wait_indefinitely())
        .expect("poll");
}

/// The colour bytes of `a` and `b` that differ, and by how much at most.
fn delta(a: &[u8], b: &[u8]) -> (usize, u8) {
    assert_eq!(a.len(), b.len(), "{} vs {} bytes", a.len(), b.len());
    let mut bytes = 0;
    let mut worst = 0;
    for (x, y) in a.as_chunks::<4>().0.iter().zip(b.as_chunks::<4>().0) {
        for c in 0..3 {
            let d = x[c].abs_diff(y[c]);
            bytes += usize::from(d != 0);
            worst = worst.max(d);
        }
    }
    (bytes, worst)
}

fn assert_same(a: &[u8], b: &[u8], what: &str) {
    let (bytes, worst) = delta(a, b);
    assert_eq!((bytes, worst), (0, 0), "{what}: {bytes} bytes differ");
}

fn assert_other(a: &[u8], b: &[u8], what: &str) {
    let (bytes, worst) = delta(a, b);
    assert!(bytes > 0, "{what}: the pictures are the same");
    eprintln!("{what}: {bytes} bytes differ, by {worst} at most");
}

/// The validation error scope `scope` saw nothing.
fn assert_no_error(scope: wgpu::ErrorScopeGuard, what: &str) {
    let error = pollster::block_on(scope.pop());
    assert!(error.is_none(), "{what}: {error:?}");
}

/// The live view at LOW (fast shading, one sample) and the still at HIGH (full shading, 4x
/// MSAA): the skinned item draws its pose as it does with the live view at HIGH, the rest pose
/// is another picture, and the live view draws after the still with its own pipelines again.
#[test]
fn a_still_with_a_skinned_item_draws_at_another_quality_than_the_live_one() {
    let (device, queue) = device();
    // A live frame has no error scope of its own: what it refuses is captured here.
    let validation = device.push_error_scope(wgpu::ErrorFilter::Validation);
    let cam = camera();
    let (mut live, item) = scene(&device, &queue, Quality::HIGH);
    eprintln!(
        "HIGH on this device: msaa {}, fast shading {}",
        live.quality().msaa,
        live.quality().fast_shading
    );
    live.set_instance_palette(item, 0, &lifted())
        .expect("palette");
    let reference = still(&mut live, cam).expect("the still at the live quality");

    let (mut low, item) = scene(&device, &queue, Quality::LOW);
    low.set_instance_palette(item, 0, &lifted())
        .expect("palette");
    let picture = still(&mut low, cam).expect("a still at another quality than the live view's");
    assert_same(&reference, &picture, "the still at another quality");

    low.set_instance_palette(item, 0, &[Mat4::IDENTITY; 2])
        .expect("palette");
    let rest = still(&mut low, cam).expect("a still of the rest pose");
    assert_other(&picture, &rest, "the lifted box against the box at rest");

    live_frame(&mut low, &device, &queue);
    assert_no_error(validation, "a live frame after the still");
}

/// The same through a photo: every sample at HIGH while the live view is at LOW.
#[test]
fn a_photo_with_a_skinned_item_draws_at_another_quality_than_the_live_one() {
    let (device, queue) = device();
    // A photo has no error scope of its own either: what it refuses is captured here.
    let validation = device.push_error_scope(wgpu::ErrorFilter::Validation);
    let cam = camera();
    let (mut live, item) = scene(&device, &queue, Quality::HIGH);
    live.set_instance_palette(item, 0, &lifted())
        .expect("palette");
    let reference = photo(&mut live, cam).expect("the photo at the live quality");

    let (mut low, item) = scene(&device, &queue, Quality::LOW);
    low.set_instance_palette(item, 0, &lifted())
        .expect("palette");
    let picture = photo(&mut low, cam).expect("a photo at another quality than the live view's");
    low.wait_gpu().expect("poll");
    assert_no_error(
        validation,
        "a photo at another quality than the live view's",
    );
    assert_same(&reference, &picture, "the photo at another quality");
}
