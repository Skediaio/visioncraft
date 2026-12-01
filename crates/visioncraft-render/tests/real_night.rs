//! A real night for a host (v21): with the ambient floor at 0 a moonless night is black, a
//! lamp lights only its own surroundings, the moon lights by its phase, shows its lit side
//! towards the sun and casts the shadows while the sun is down, and the star field turns as
//! the host asks. Headless renders at 480x270 on the adapter `headless_device` finds (a
//! software rasteriser will do: nothing here is compared with a stored picture). Each test
//! prints what it measured, and writes its pictures to `target/tmp/real_night/`.

use std::path::PathBuf;
use std::sync::OnceLock;

use glam::{Mat4, Quat, Vec2, Vec3};
use visioncraft_render::demo::{self, Camera};
use visioncraft_render::{
    Light, LightKind, Moon, Quality, Renderer, Sun, headless_device, moon_illuminance,
};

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

/// A moon with the lit fraction `illuminated` and the illuminance `moon_illuminance` gives
/// for it.
fn moon(azimuth_deg: f32, elevation_deg: f32, illuminated: f32) -> Moon {
    Moon {
        direction: Sun::from_angles(azimuth_deg, elevation_deg).direction,
        illuminated,
        waxing: true,
        illuminance_lux: moon_illuminance(illuminated),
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

/// A full moon lights the garden more than a quarter moon, and a quarter moon more than no
/// moon (or a moon below the horizon): the sky's illuminance in proportion to the moon's
/// light, the ground's brightness as the tone map shows it.
#[test]
fn a_full_moon_lights_more_than_a_quarter_moon() {
    let mut r = renderer();
    garden(&mut r, false);
    night(&mut r, demo::garden_camera(ASPECT), -4.0);
    r.set_ambient_floor(0.0);
    let mut measured = Vec::new();
    for (name, k, elevation) in [
        ("none", None, 35.0),
        ("below", Some(1.0), -10.0),
        ("quarter", Some(0.5), 35.0),
        ("full", Some(1.0), 35.0),
    ] {
        r.set_moon(k.map(|k| moon(150.0, elevation, k)));
        let px = still(&mut r);
        let sky = luma(r.sky_illuminance().to_array());
        let ground = luma(mean(&px, 0, 2 * H / 3, W, H));
        picture(&format!("night_moon_{name}"), &px);
        eprintln!(
            "{name} moon, EV -4: sky illuminance luma {sky:.5} lux, ground mean luma {ground:.2}/255."
        );
        measured.push((name, sky, ground));
    }
    let get = |name: &str| {
        measured
            .iter()
            .find(|m| m.0 == name)
            .map(|m| (m.1, m.2))
            .expect("measured")
    };
    let (none_sky, none_ground) = get("none");
    let (below_sky, below_ground) = get("below");
    let (quarter_sky, quarter_ground) = get("quarter");
    let (full_sky, full_ground) = get("full");
    assert!(none_sky < 1e-6 && none_ground < 0.02, "{measured:?}");
    assert!(
        below_sky < 1e-6 && below_ground < 0.02,
        "a moon below the horizon lights something: {measured:?}"
    );
    assert!(quarter_sky > 1e-4 && quarter_ground > 2.0, "{measured:?}");
    assert!(full_sky > quarter_sky * 5.0, "{measured:?}");
    assert!(full_ground > quarter_ground * 2.0, "{measured:?}");
}

/// The moon's lit side faces the sun: a quarter moon with the sun to the right of it (below
/// the horizon) is lit on the right, with the sun to the left on the left; a full moon is lit
/// all over. Seen through a telephoto lens: the disc is 24 pixels across. Without bloom,
/// which veils the dark side of an overexposed disc in grey.
#[test]
fn the_lit_side_of_the_moon_faces_the_sun() {
    let mut r = renderer();
    let eye = Vec3::new(0.0, 1.7, 0.0);
    let towards = Sun::from_angles(0.0, 19.3).direction;
    let cam = (
        Mat4::look_at_rh(eye, eye + towards * 100.0, Vec3::Y),
        Mat4::perspective_rh(6f32.to_radians(), ASPECT, 0.1, 1000.0),
        eye,
    );
    night(&mut r, cam, 3.0);
    r.set_ambient_floor(0.0);
    r.set_bloom(0.0);
    let centre = Vec2::new(W as f32 / 2.0, H as f32 / 2.0);
    let side = |px: &[u8], x: f32| {
        luma(mean(
            px,
            (centre.x + x - 3.0) as u32,
            (centre.y - 4.0) as u32,
            (centre.x + x + 3.0) as u32,
            (centre.y + 4.0) as u32,
        ))
    };
    let full = Moon {
        direction: towards,
        illuminated: 1.0,
        waxing: false,
        illuminance_lux: moon_illuminance(1.0),
    };
    for (name, azimuth) in [("right", 90.0), ("left", 270.0)] {
        // The sun a hand's width to the side of the moon and twenty degrees down.
        r.set_sun(&Sun::from_angles(azimuth, -20.0));
        r.set_moon(Some(Moon {
            illuminated: 0.5,
            waxing: true,
            illuminance_lux: moon_illuminance(0.5),
            ..full
        }));
        let px = still(&mut r);
        picture(&format!("moon_quarter_sun_{name}"), &px);
        let (left, right) = (side(&px, -6.0), side(&px, 6.0));
        eprintln!(
            "quarter moon with the sun to the {name}: left {left:.1}/255, right {right:.1}/255."
        );
        if name == "right" {
            assert!(right > 100.0 && left < 10.0, "right {right}, left {left}");
        } else {
            assert!(left > 100.0 && right < 10.0, "right {right}, left {left}");
        }
    }
    r.set_moon(Some(full));
    let px = still(&mut r);
    picture("moon_full", &px);
    let (left, right) = (side(&px, -6.0), side(&px, 6.0));
    assert!(
        left > 100.0 && right > 100.0,
        "full moon: left {left}, right {right}"
    );
}

/// With the sun down the moon casts the shadows: with the moon behind the house, its shadow
/// lies over the ground in front of it; with the moon in front of the house the same ground
/// is lit. The shadow is not black: the moonlit sky lights it with a tenth of the moon's
/// light, which the tone map shows as near half the brightness.
#[test]
fn the_moon_casts_shadows_while_the_sun_is_down() {
    let mut r = renderer();
    demo::house(&mut r);
    r.set_ambient_floor(0.0);
    let full = |direction: Vec3| Moon {
        direction,
        illuminated: 1.0,
        waxing: false,
        illuminance_lux: moon_illuminance(1.0),
    };
    // High in the north-west, behind the house: its shadow falls towards the camera.
    r.set_moon(Some(full(Vec3::new(-0.5, 0.7, -0.5).normalize())));
    night(&mut r, demo::house_camera(ASPECT), -4.0);
    let px = still(&mut r);
    picture("moon_shadow", &px);
    let shadow = at(&r, &px, Vec3::new(-1.0, 0.0, 4.0), 2);
    let lit = at(&r, &px, Vec3::new(3.0, 0.0, 7.5), 2);
    // High in the south-east, behind the camera: the same ground is lit.
    r.set_moon(Some(full(Vec3::new(0.5, 0.7, 0.5).normalize())));
    let px = still(&mut r);
    picture("moon_no_shadow", &px);
    let relit = at(&r, &px, Vec3::new(-1.0, 0.0, 4.0), 2);
    eprintln!(
        "full moon, EV -4: moonlit ground {lit:.1}/255, the ground in the house's shadow {shadow:.1}/255, \
         the same ground with the moon in front of the house {relit:.1}/255."
    );
    assert!(lit > 8.0, "the moon lights nothing: {lit}");
    // A tenth of the light in the shadow, near half its brightness after the tone map.
    let linear = |c: f32| (c / 255.0).powf(2.2);
    assert!(
        shadow < lit * 0.6 && linear(shadow) < linear(lit) / 4.0,
        "no moon shadow behind the house: {shadow} vs {lit}"
    );
    assert!(
        relit > shadow * 1.5 && relit > lit * 0.5,
        "the shadow did not move with the moon: {relit} vs {shadow}, {lit}"
    );
}

/// The pictures of the report: the garden with one lamp on a moonless night, under a quarter
/// moon and under a full moon, at EV -3 (exposed for the moonlight). The lawn far from the
/// lamp is black, faintly lit, and lit.
#[test]
fn garden_renders_moonless_quarter_full() {
    let mut r = renderer();
    garden(&mut r, true);
    night(&mut r, demo::garden_camera(ASPECT), -3.0);
    r.set_ambient_floor(0.0);
    let mut far = Vec::new();
    for (name, k) in [
        ("moonless", None),
        ("quarter", Some(0.5)),
        ("full", Some(1.0)),
    ] {
        r.set_moon(k.map(|k| moon(150.0, 35.0, k)));
        let px = still(&mut r);
        picture(&format!("render_{name}"), &px);
        let lawn = at(&r, &px, Vec3::new(4.0, 0.0, 14.0), 3);
        let pool = at(&r, &px, Vec3::new(-1.0, 0.0, 6.0), 3);
        far.push(lawn);
        eprintln!(
            "{name} night with one lamp, EV -3: the lawn by the lamp {pool:.1}/255, the lawn 9 m off {lawn:.2}/255."
        );
    }
    assert!(far[0] < 0.5, "{far:?}");
    assert!(far[1] > far[0] + 0.5, "{far:?}");
    assert!(far[2] > far[1] * 2.0 && far[2] > 10.0, "{far:?}");
}

/// The star field as the host turns it: the identity leaves every pixel as it was; with the
/// camera looking at the zenith, a half turn about the vertical (the axis it looks along)
/// gives the same picture turned half way round in the image, pixel for pixel (a world
/// direction shows the star the field has at `rotation * d`); and brightness 0 leaves a black
/// sky. EV 0 shows the brightest stars.
#[test]
fn the_star_field_turns_and_dims_as_asked() {
    let mut r = renderer();
    let eye = Vec3::new(0.0, 1.7, 0.0);
    let cam = (
        Mat4::look_at_rh(eye, eye + Vec3::Y, Vec3::Z),
        Mat4::perspective_rh(90f32.to_radians(), ASPECT, 0.1, 1000.0),
        eye,
    );
    night(&mut r, cam, 0.0);
    r.set_ambient_floor(0.0);
    let plain = still(&mut r);
    r.set_stars(1.0, Quat::IDENTITY);
    let same = still(&mut r);
    // Half a turn about the vertical, the view axis: the quaternion exactly (axis, 0).
    r.set_stars(1.0, Quat::from_xyzw(0.0, 1.0, 0.0, 0.0));
    let turned = still(&mut r);
    picture("stars_as_drawn", &plain);
    picture("stars_turned_half_way", &turned);
    r.set_stars(0.0, Quat::IDENTITY);
    let off = still(&mut r);
    picture("stars_off", &off);
    r.set_stars(4.0, Quat::IDENTITY);
    let brighter = still(&mut r);
    picture("stars_four_times_brighter", &brighter);
    // The plain picture turned half way round in the image.
    let mut flipped = vec![0u8; plain.len()];
    for y in 0..H as usize {
        for x in 0..W as usize {
            let (a, b) = (
                (y * W as usize + x) * 4,
                ((H as usize - 1 - y) * W as usize + (W as usize - 1 - x)) * 4,
            );
            flipped[a..a + 4].copy_from_slice(&plain[b..b + 4]);
        }
    }
    let sky = |px: &[u8]| luma(mean(px, 0, 0, W, H));
    let (a, b, c, d) = (sky(&plain), sky(&turned), sky(&off), sky(&brighter));
    eprintln!(
        "stars, EV 0: mean luma as drawn {a:.4}/255, turned half way {b:.4}/255, \
         brightness 0 {c:.4}/255, brightness 4 {d:.4}/255; pixels that differ from the picture \
         turned in the image: {}.",
        turned
            .chunks(4)
            .zip(flipped.chunks(4))
            .filter(|(p, q)| p[..3] != q[..3])
            .count()
    );
    assert_eq!(plain, same, "the identity rotation changed the picture");
    // (A rounding step in the turned ray may move a star's edge by one step of 255. On a GPU
    // the pixel ray comes from the inverse projection (`ndc_ray`), whose f32 rounding is not
    // mirror-symmetric across the image: on an Intel Iris Xe one star-edge pixel of 129,600 moves
    // by more than a step. A field that did not turn, or turned wrongly, moves thousands.)
    let off_by = turned
        .chunks(4)
        .zip(flipped.chunks(4))
        .filter(|(p, q)| (0..3).any(|c| p[c].abs_diff(q[c]) > 1))
        .count();
    assert!(
        off_by <= 8,
        "the turned field is not the picture turned in the image: {off_by} pixels off"
    );
    assert!(a > 0.001, "no stars drawn: {a}");
    assert!(plain != turned, "the turn changed nothing");
    assert_eq!(c, 0.0, "the sky is not black at brightness 0: {c}");
    assert!(d > a * 1.5, "brightness 4 dims the stars: {d} vs {a}");
}
