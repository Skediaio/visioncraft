//! A real night for a host (v21): with the ambient floor at 0 a moonless night is black, and a
//! lamp lights only its own surroundings. Headless renders at 480x270 on the adapter
//! `headless_device` finds (a software rasteriser will do: nothing here is compared with a
//! stored picture). Each test prints what it measured, and writes its pictures to
//! `target/tmp/real_night/`.

use std::path::PathBuf;
use std::sync::OnceLock;

use glam::{Mat4, Vec3};
use visioncraft_render::demo::{self, Camera};
use visioncraft_render::{Light, LightKind, Quality, Renderer, headless_device};

const W: u32 = 480;
const H: u32 = 270;
const ASPECT: f32 = W as f32 / H as f32;

/// The garden's post lamp by the pond (`demo::garden`, its third lamp).
const LAMP: Vec3 = Vec3::new(0.9, 1.0, 6.0);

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

fn draw(r: &mut Renderer) {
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
    let stride = (W * 4).next_multiple_of(256) as usize;
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: (stride * H as usize) as u64,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    encoder.copy_texture_to_buffer(
        r.output_texture().as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(stride as u32),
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
    let padded = buffer
        .slice(..)
        .get_mapped_range()
        .expect("mapped")
        .to_vec();
    padded
        .chunks(stride)
        .flat_map(|row| &row[..(W * 4) as usize])
        .copied()
        .collect()
}

/// A picture with everything settled: three frames (the shadows and the environment cube
/// spread over frames), then one that finishes the environment, then the frame read back.
fn still(r: &mut Renderer) -> Vec<u8> {
    for _ in 0..3 {
        draw(r);
    }
    r.finish_environment();
    draw(r);
    capture(r)
}

/// Mean RGB (0..255) of a pixel rectangle (clipped to the picture).
fn mean(pixels: &[u8], x0: u32, y0: u32, x1: u32, y1: u32) -> [f32; 3] {
    let (x0, y0, x1, y1) = (x0.min(W), y0.min(H), x1.min(W), y1.min(H));
    let mut sum = [0.0; 3];
    for y in y0..y1 {
        for x in x0..x1 {
            let i = ((y * W + x) * 4) as usize;
            for c in 0..3 {
                sum[c] += pixels[i + c] as f32;
            }
        }
    }
    sum.map(|s| s / ((x1 - x0) * (y1 - y0)) as f32)
}

fn luma(c: [f32; 3]) -> f32 {
    0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2]
}

/// Mean luminance (0..255) of a square of `radius` round the pixel a world point projects to.
fn at(r: &Renderer, pixels: &[u8], p: Vec3, radius: u32) -> f32 {
    let q = r.project(p).expect("in view");
    let (x, y) = (q.x as u32, q.y as u32);
    luma(mean(
        pixels,
        x.saturating_sub(radius),
        y.saturating_sub(radius),
        x + radius + 1,
        y + radius + 1,
    ))
}

fn write_png(path: &PathBuf, pixels: &[u8]) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    let mut enc = png::Encoder::new(std::fs::File::create(path).expect("png file"), W, H);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header()
        .expect("png header")
        .write_image_data(pixels)
        .expect("png data");
}

fn out_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("real_night")
}

fn picture(name: &str, pixels: &[u8]) {
    write_png(&out_dir().join(format!("{name}.png")), pixels);
}

/// The camera, the sun far below the horizon, and the exposure (EV 100).
fn night(r: &mut Renderer, cam: Camera, ev100: f32) {
    let (view, proj, eye) = cam;
    r.set_camera(view, proj, eye);
    r.set_sun(&demo::night_sun());
    r.set_exposure(ev100);
}

/// The demo garden with its four glowing lamp bulbs taken out (they glow whether or not
/// their lights are on, and light nothing), and with the post lamp by the pond on or off: one
/// light and, on, one glowing bulb.
fn garden(r: &mut Renderer, lamp: bool) {
    let g = demo::garden_scene(r);
    r.remove_item(g.bulbs);
    if lamp {
        let glow = r.add_material(&demo::bulb_glow());
        r.add_item(g.bulb_mesh, glow, &[Mat4::from_translation(LAMP)]);
        r.set_lights(&[Light {
            position: LAMP,
            kind: LightKind::Point,
            color: demo::WARM,
            intensity: 500.0,
            range_m: 8.0,
        }]);
    }
}

/// With the floor at 0 and no lights a moonless night is black: no sky light, a black
/// ground, and of the whole picture at EV 1 not one star left over the half step of 255 (its
/// mean luminance). The default floor keeps the dim blue-grey night the renderer always drew.
#[test]
fn a_moonless_night_is_black_without_the_floor() {
    let mut r = renderer();
    garden(&mut r, false);
    night(&mut r, demo::garden_camera(ASPECT), 1.0);
    let floor = still(&mut r);
    let sky_floor = r.sky_illuminance();
    picture("night_floor_1", &floor);
    r.set_ambient_floor(0.0);
    let black = still(&mut r);
    let sky = r.sky_illuminance();
    picture("night_moonless", &black);
    let ground = |px: &[u8]| luma(mean(px, 0, 2 * H / 3, W, H));
    let whole = |px: &[u8]| luma(mean(px, 0, 0, W, H));
    let top = |px: &[u8]| luma(mean(px, 0, 0, W, 10));
    eprintln!(
        "moonless night, EV 1. Floor 1: sky illuminance {:.4?} lux, sky rows mean luma {:.2}/255, \
         ground {:.2}/255, whole picture {:.3}/255. Floor 0: sky illuminance luma {:.2e} lux, \
         sky rows {:.3}/255, ground {:.3}/255, whole picture {:.4}/255.",
        sky_floor,
        top(&floor),
        ground(&floor),
        whole(&floor),
        luma(sky.to_array()),
        top(&black),
        ground(&black),
        whole(&black),
    );
    assert!(
        sky.x < 1e-6 && sky.y < 1e-6 && sky.z < 1e-6,
        "sky illuminance {sky}"
    );
    assert!(
        ground(&black) < 0.02,
        "the ground is not black: {} / 255",
        ground(&black)
    );
    assert!(
        whole(&black) < 0.5,
        "the picture is not black: {} / 255",
        whole(&black)
    );
    // Today's night is kept: the floor's sky is in the ambient light and drawn.
    assert!(sky_floor.x > 0.02 && sky_floor.z > 0.05, "{sky_floor}");
    assert!(
        top(&floor) > top(&black) + 5.0,
        "{} vs {}",
        top(&floor),
        top(&black)
    );
    assert!(ground(&floor) > ground(&black), "the floor's ground");
}

/// A moonless night at floor 0 with one lamp: the lamp's own pool of light is lit, the pond
/// nine metres off is black, and the sky holds nothing (at EV 1 the stars are below black).
#[test]
fn a_lamp_lights_only_its_own_surroundings() {
    let mut r = renderer();
    garden(&mut r, true);
    night(&mut r, demo::garden_camera(ASPECT), 1.0);
    r.set_ambient_floor(0.0);
    let px = still(&mut r);
    picture("night_one_lamp", &px);
    let pool = at(&r, &px, Vec3::new(-1.0, 0.0, 6.0), 3);
    let far = at(&r, &px, Vec3::new(9.0, 0.0, 8.0), 4);
    let top = luma(mean(&px, 0, 0, W, 10));
    eprintln!(
        "one lamp, EV 1: ground by the lamp {pool:.1}/255, the pond 9 m off {far:.3}/255, \
         the sky rows {top:.3}/255."
    );
    assert!(pool > 25.0, "the lamp lights nothing: {pool}");
    assert!(far < 1.0, "light far from the lamp: {far}");
    assert!(top < 1.0, "the sky is not black: {top}");
}
