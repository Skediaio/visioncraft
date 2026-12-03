//! Headless reference-image tests on the real GPU. Each scene renders at
//! 480x270 and is compared with tests/reference/<name>.png: a pixel differs
//! when any channel is off by more than `TOLERANCE`, and at most
//! `MAX_DIFFERING` pixels may differ. Every run writes the actual image to
//! target/tmp/reference/<name>.png, plus <name>-diff.png on failure.
//!
//! Regenerate the references: `VISIONCRAFT_UPDATE_REFERENCES=1 cargo test -p visioncraft-render`.
//! No adapter means failure (the device `expect`s), never a silent skip.

use std::path::PathBuf;
use std::sync::OnceLock;

use glam::{Mat4, Vec3};
use visioncraft_render::demo::{self, Camera, MeshData, PlantShape};
use visioncraft_render::{
    Atmosphere, DEFAULT_PCSS_MAX_RADIUS_M, HdriImage, LineVertex, Material, Quality, Renderer,
    ShadowFilter, Sky, Sun, headless_device,
};

const W: u32 = 480;
const H: u32 = 270;
const TOLERANCE: u8 = 10;
const MAX_DIFFERING: usize = (W * H / 400) as usize; // 0.25 %

fn gpu() -> &'static (wgpu::Device, wgpu::Queue) {
    static GPU: OnceLock<(wgpu::Device, wgpu::Queue)> = OnceLock::new();
    GPU.get_or_init(|| {
        pollster::block_on(headless_device()).expect("headless wgpu device (no adapter?)")
    })
}

fn renderer(w: u32, h: u32) -> Renderer {
    let (device, queue) = gpu();
    let mut r = Renderer::new(device, queue, wgpu::TextureFormat::Rgba8UnormSrgb);
    r.resize(w, h);
    r.set_quality(Quality::HIGH);
    r
}

fn setup(r: &mut Renderer, (view, proj, eye): Camera, sun: Sun, ev100: f32) {
    r.set_camera(view, proj, eye);
    r.set_sun(&sun);
    r.set_exposure(ev100);
}

/// Renders one frame and reads the output back as tightly packed RGBA8.
fn capture(r: &mut Renderer, w: u32, h: u32) -> Vec<u8> {
    let (device, queue) = gpu();
    let mut encoder = device.create_command_encoder(&Default::default());
    r.render(&mut encoder);
    let stride = (w * 4).next_multiple_of(256);
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: (stride * h) as u64,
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
                rows_per_image: Some(h),
            },
        },
        wgpu::Extent3d {
            width: w,
            height: h,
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
        .expect("mapped range")
        .to_vec();
    padded
        .chunks(stride as usize)
        .flat_map(|row| &row[..(w * 4) as usize])
        .copied()
        .collect()
}

fn write_png(path: &PathBuf, pixels: &[u8], w: u32, h: u32) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    let mut enc = png::Encoder::new(std::fs::File::create(path).expect("png file"), w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header()
        .expect("png header")
        .write_image_data(pixels)
        .expect("png data");
}

fn read_png(path: &PathBuf) -> Option<(Vec<u8>, u32, u32)> {
    let decoder = png::Decoder::new(std::fs::File::open(path).ok()?);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    (info.color_type == png::ColorType::Rgba)
        .then(|| (buf[..info.buffer_size()].to_vec(), info.width, info.height))
}

fn out_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("reference")
}

fn check(name: &str, pixels: &[u8]) {
    let actual = out_dir().join(format!("{name}.png"));
    write_png(&actual, pixels, W, H);
    let reference = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/reference")
        .join(format!("{name}.png"));
    if std::env::var_os("VISIONCRAFT_UPDATE_REFERENCES").is_some() {
        write_png(&reference, pixels, W, H);
        eprintln!("updated {}", reference.display());
        return;
    }
    // The references are made on a hardware GPU. A software rasteriser (CI) differs in
    // foliage and water by more than the tolerance, so there the pictures are only rendered.
    if std::env::var_os("VISIONCRAFT_RENDER_ONLY").is_some() {
        return;
    }
    let Some((expected, w, h)) = read_png(&reference) else {
        panic!(
            "missing {}; run with VISIONCRAFT_UPDATE_REFERENCES=1",
            reference.display()
        );
    };
    assert_eq!((w, h), (W, H), "reference size");
    let mut diff = vec![0u8; pixels.len()];
    let mut differing = 0;
    for (i, (a, e)) in pixels.chunks(4).zip(expected.chunks(4)).enumerate() {
        let d = (0..3).map(|c| a[c].abs_diff(e[c])).max().unwrap_or(0);
        let bad = d > TOLERANCE;
        differing += bad as usize;
        diff[i * 4..i * 4 + 4].copy_from_slice(&if bad {
            [255, 0, 0, 255]
        } else {
            [d * 8, d * 8, d * 8, 255]
        });
    }
    if differing > MAX_DIFFERING {
        let path = out_dir().join(format!("{name}-diff.png"));
        write_png(&path, &diff, W, H);
        panic!(
            "{name}: {differing} pixels differ by more than {TOLERANCE} (allowed {MAX_DIFFERING}); see {} and {}",
            actual.display(),
            path.display()
        );
    }
}

/// Mean RGB of a pixel rectangle, for picture-level assertions.
fn mean(pixels: &[u8], x0: u32, y0: u32, x1: u32, y1: u32) -> [f32; 3] {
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

#[test]
fn a_pbr_spheres_noon() {
    let mut r = renderer(W, H);
    demo::spheres(&mut r);
    setup(
        &mut r,
        demo::spheres_camera(W as f32 / H as f32),
        demo::noon_sun(),
        15.0,
    );
    let px = capture(&mut r, W, H);
    // The sky at the top is blue, brighter than black, not blown out.
    let sky = mean(&px, 0, 0, W, 10);
    assert!(
        sky[2] > sky[0] && sky[2] > 60.0 && sky[2] < 250.0,
        "sky {sky:?}"
    );
    check("a_pbr_spheres_noon", &px);
}

#[test]
fn b_house_evening() {
    let mut r = renderer(W, H);
    demo::house(&mut r);
    setup(
        &mut r,
        demo::house_camera(W as f32 / H as f32),
        demo::evening_sun(),
        14.0,
    );
    let px = capture(&mut r, W, H);
    check("b_house_evening", &px);
}

#[test]
fn c_overlay_lines() {
    let mut r = renderer(W, H);
    demo::house(&mut r);
    setup(
        &mut r,
        demo::house_camera(W as f32 / H as f32),
        demo::noon_sun(),
        15.0,
    );
    let mut tested = demo::grid_lines(10, 1.0, [40, 40, 48, 200], 1.0);
    // A thick red line running behind the house (partly hidden by it).
    tested.extend([
        LineVertex {
            position: [-7.0, 1.5, -5.0],
            color: [230, 40, 30, 255],
            width: 4.0,
        },
        LineVertex {
            position: [7.0, 1.5, -5.0],
            color: [230, 40, 30, 255],
            width: 4.0,
        },
    ]);
    let on_top = {
        let mut v = demo::box_lines(
            Vec3::new(-4.8, 0.0, -3.8),
            Vec3::new(4.8, 3.25, 3.8),
            [255, 160, 0, 255],
            2.0,
        );
        // Points (equal ends) on the table tops, one behind the house.
        for p in [
            [-2.4, 0.76, 5.6],
            [0.6, 0.76, 6.4],
            [3.0, 0.76, 5.2],
            [0.0, 1.0, -6.0],
        ] {
            let v0 = LineVertex {
                position: p,
                color: [30, 120, 255, 255],
                width: 8.0,
            };
            v.extend([v0, v0]);
        }
        v
    };
    r.set_overlay_lines(&tested);
    r.set_overlay_lines_on_top(&on_top);
    let px = capture(&mut r, W, H);
    check("c_overlay_lines", &px);
    // The projected label anchor for a table lands inside the image.
    let p = r
        .project(Vec3::new(-2.4, 0.76, 5.6))
        .expect("in front of the camera");
    assert!(
        p.x > 0.0 && p.x < W as f32 && p.y > 0.0 && p.y < H as f32,
        "{p}"
    );
    assert!(
        r.project(Vec3::new(30.0, 1.0, 40.0)).is_none(),
        "behind the camera"
    );
}

#[test]
fn d_face_highlight() {
    let mut r = renderer(W, H);
    let house = demo::house(&mut r);
    let aspect = W as f32 / H as f32;
    setup(
        &mut r,
        demo::camera(Vec3::new(2.5, 1.7, 8.5), Vec3::new(0.0, 1.3, 2.6), aspect),
        demo::noon_sun(),
        15.0,
    );
    let plain = capture(&mut r, W, H);
    r.set_highlight(Some((house.block, house.door_face)));
    let lit = capture(&mut r, W, H);
    check("d_face_highlight", &lit);
    // Only the door changes, and it turns bluer.
    let changed = plain
        .chunks(4)
        .zip(lit.chunks(4))
        .filter(|(a, b)| a[..3] != b[..3])
        .count();
    assert!(
        changed > 200 && changed < (W * H / 4) as usize,
        "{changed} pixels changed"
    );
    let blue = |px: &[u8]| {
        let c = mean(px, W / 2 - 10, H / 2 - 10, W / 2 + 10, H / 2 + 10);
        c[2] - c[0]
    };
    assert!(blue(&lit) > blue(&plain) + 5.0, "door not tinted");
}

/// Re-tessellation: replacing and removing meshes between frames must work.
#[test]
fn replace_and_remove_meshes() {
    let mut r = renderer(160, 90);
    let house = demo::house(&mut r);
    setup(
        &mut r,
        demo::house_camera(16.0 / 9.0),
        demo::noon_sun(),
        15.0,
    );
    capture_any(&mut r);
    let mut smaller = demo::MeshData::default();
    smaller.add_box(Vec3::new(-2.0, 0.0, -2.0), Vec3::new(2.0, 2.0, 2.0));
    r.replace_mesh(house.block, &smaller.mesh())
        .expect("replace");
    r.set_highlight(Some((house.block, 3)));
    capture_any(&mut r);
    r.remove_mesh(house.block);
    capture_any(&mut r);
    assert!(
        r.replace_mesh(house.block, &smaller.mesh()).is_err(),
        "removed meshes stay removed"
    );
    let bad = visioncraft_render::Mesh {
        indices: &[0, 1, 99],
        ..smaller.mesh()
    };
    assert!(r.add_mesh(&bad).is_err(), "out-of-range index accepted");
    for q in [Quality::LOW, Quality::MEDIUM, Quality::HIGH] {
        r.set_quality(q);
        capture_any(&mut r);
    }
}

/// A few frames, so the environment cube catches up with a moved sun (it
/// is spread over frames).
fn settle(r: &mut Renderer) {
    for _ in 0..3 {
        capture_any(r);
    }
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

#[test]
fn e_brick_walls_triplanar() {
    let mut r = renderer(W, H);
    demo::brick_walls(&mut r);
    setup(
        &mut r,
        demo::brick_walls_camera(W as f32 / H as f32),
        demo::afternoon_sun(),
        15.0,
    );
    let px = capture(&mut r, W, H);
    // Bricks are red-brown, not grey: the albedo map is applied (sunlit
    // wall on the right).
    let wall = mean(&px, 320, 100, 400, 150);
    assert!(wall[0] > wall[2] + 15.0, "wall {wall:?}");
    check("e_brick_walls_triplanar", &px);
}

/// The foliage tree under wind at two fixed times: the leaves (and their
/// shadow on the wall) move between the two.
#[test]
fn f_foliage_wind() {
    let mut r = renderer(W, H);
    demo::foliage_tree(&mut r);
    setup(
        &mut r,
        demo::foliage_camera(W as f32 / H as f32),
        demo::foliage_sun(),
        15.0,
    );
    r.set_time(0.0);
    let a = capture(&mut r, W, H);
    check("f_foliage_wind_t0", &a);
    r.set_time(1.7);
    let b = capture(&mut r, W, H);
    check("f_foliage_wind_t1", &b);
    let changed = a
        .chunks(4)
        .zip(b.chunks(4))
        .filter(|(x, y)| x.iter().zip(y.iter()).any(|(p, q)| p.abs_diff(*q) > 20))
        .count();
    assert!(changed > 500, "wind moved only {changed} pixels");
}

#[test]
fn g_lod_row() {
    let mut r = renderer(W, H);
    demo::lod_row(&mut r);
    setup(
        &mut r,
        demo::lod_camera(W as f32 / H as f32),
        demo::afternoon_sun(),
        15.0,
    );
    let px = capture(&mut r, W, H);
    check("g_lod_row", &px);
}

#[test]
fn h_glass_room() {
    let mut r = renderer(W, H);
    demo::glass_room(&mut r);
    setup(
        &mut r,
        demo::glass_camera(W as f32 / H as f32),
        demo::afternoon_sun(),
        15.0,
    );
    let px = capture(&mut r, W, H);
    check("h_glass_room", &px);
}

#[test]
fn i_pond() {
    let mut r = renderer(W, H);
    demo::pond(&mut r);
    setup(
        &mut r,
        demo::pond_camera(W as f32 / H as f32),
        demo::afternoon_sun(),
        15.0,
    );
    r.set_time(3.0);
    let px = capture(&mut r, W, H);
    check("i_pond", &px);
}

/// A beach and the sea: the surf breaking over the shallows, the swash on the sand, the water
/// ending at the waterline (never over the dry sand above it).
#[test]
fn v_sea_beach() {
    let mut r = renderer(W, H);
    demo::beach(&mut r);
    setup(
        &mut r,
        demo::beach_camera(W as f32 / H as f32),
        demo::afternoon_sun(),
        14.0,
    );
    r.set_time(20.0);
    let px = capture(&mut r, W, H);
    check("v_sea_beach", &px);
}

/// The house at night: three point lights and a spot, manual exposure.
#[test]
fn j_night_lights() {
    let mut r = renderer(W, H);
    demo::house(&mut r);
    assert_eq!(r.set_lights(&demo::house_lights()), 0, "no light dropped");
    setup(
        &mut r,
        demo::house_camera(W as f32 / H as f32),
        demo::night_sun(),
        2.0,
    );
    let px = capture(&mut r, W, H);
    // The lit wall is brighter than the unlit sky above the roof.
    let wall = mean(&px, 150, 120, 330, 150);
    let sky = mean(&px, 0, 0, W, 10);
    assert!(wall[0] > sky[0] + 20.0, "wall {wall:?} sky {sky:?}");
    check("j_night_lights", &px);
}

#[test]
fn k_clay() {
    let mut r = renderer(W, H);
    demo::garden(&mut r);
    r.set_clay(true);
    setup(
        &mut r,
        demo::garden_camera(W as f32 / H as f32),
        demo::afternoon_sun(),
        15.0,
    );
    let px = capture(&mut r, W, H);
    check("k_clay", &px);
}

/// Stills: arbitrary size at HIGH quality without disturbing the live view,
/// errors (not panics) for impossible sizes.
#[test]
fn stills_leave_the_live_view_alone() {
    let mut r = renderer(160, 90);
    r.set_quality(Quality::LOW);
    demo::house(&mut r);
    let cam = demo::house_camera(16.0 / 9.0);
    setup(&mut r, cam, demo::noon_sun(), 15.0);
    settle(&mut r);
    let before = capture(&mut r, 160, 90);
    let (view, proj, eye) = demo::spheres_camera(4.0 / 3.0);
    let still = r
        .render_still(400, 300, view, proj, eye)
        .expect("still")
        .wait()
        .expect("pixels");
    assert_eq!(still.len(), 400 * 300 * 4);
    assert!(
        still.chunks(4).any(|p| p[0] != still[0]),
        "not a blank image"
    );
    let after = capture(&mut r, 160, 90);
    assert_eq!(before, after, "the live frame changed");
    assert_eq!(r.quality(), Quality::LOW);
    assert!(r.render_still(5000, 100, view, proj, eye).is_err());
    assert!(r.render_still(0, 100, view, proj, eye).is_err());
}

/// Haze and the infinite ground on a long view over the garden's field: the
/// ground near the horizon takes the haze colour, so it is closer to the
/// sky just above the horizon than to the lawn in the foreground.
#[test]
fn l_haze_long_view() {
    let mut r = renderer(W, H);
    demo::garden(&mut r);
    r.set_time(2.0);
    let aspect = W as f32 / H as f32;
    let cam = demo::camera(
        Vec3::new(-6.0, 1.7, -12.0),
        Vec3::new(-40.0, 1.2, -60.0),
        aspect,
    );
    setup(&mut r, cam, demo::afternoon_sun(), 14.7);
    let px = capture(&mut r, W, H);
    let horizon = r
        .project(Vec3::new(-6.0, 1.7, -12.0) + Vec3::new(-34.0, 0.0, -48.0).normalize() * 1e5)
        .expect("horizon in view")
        .y as u32;
    let sky = mean(&px, 0, horizon - 6, W, horizon - 3);
    let far_ground = mean(&px, 0, horizon + 1, W, horizon + 3);
    let near_ground = mean(&px, 0, H - 20, W, H);
    let d = |a: [f32; 3], b: [f32; 3]| (0..3).map(|i| (a[i] - b[i]).abs()).sum::<f32>();
    assert!(
        d(far_ground, sky) < d(far_ground, near_ground),
        "far ground {far_ground:?}, sky {sky:?}, near ground {near_ground:?}"
    );
    check("l_haze_long_view", &px);
}

/// A photographic sky from a small procedural equirectangular image: blue
/// above, a warm band at the horizon in the east, a grey ground below.
#[test]
fn m_hdri_sky() {
    let (w, h) = (128u32, 64u32);
    let mut rgb = Vec::new();
    for y in 0..h {
        let elevation = 90.0 - 180.0 * (y as f32 + 0.5) / h as f32;
        for x in 0..w {
            let azimuth = ((x as f32 + 0.5) / w as f32 - 0.5) * 360.0;
            let east = (-(azimuth - 90.0).powi(2) / 800.0).exp();
            let c = if elevation >= 0.0 {
                let horizon = (-elevation / 8.0).exp();
                [
                    0.25 + 0.9 * horizon * east,
                    0.45 + 0.4 * horizon * east,
                    1.0 - 0.3 * horizon,
                ]
            } else {
                [0.12, 0.12, 0.11]
            };
            rgb.extend(c);
        }
    }
    let mut r = renderer(W, H);
    demo::spheres(&mut r);
    r.set_sky(&Sky::Hdri {
        image: HdriImage {
            width: w,
            height: h,
            rgb: &rgb,
        },
        rotation_deg: 0.0,
        intensity: 8000.0,
    })
    .expect("hdri");
    // Looking east, a little up: the warm band on the horizon.
    let aspect = W as f32 / H as f32;
    let cam = demo::camera(Vec3::new(-3.0, 1.0, 0.0), Vec3::new(10.0, 3.5, 0.0), aspect);
    let sun = Sun {
        illuminance: 0.0,
        ..demo::noon_sun()
    };
    setup(&mut r, cam, sun, 12.5);
    r.set_atmosphere(&Atmosphere {
        haze: 0.0,
        ..Default::default()
    });
    let px = capture(&mut r, W, H);
    let top = mean(&px, 0, 0, W, 10);
    assert!(
        top[2] > top[0] + 20.0,
        "top of the frame is blue sky: {top:?}"
    );
    check("m_hdri_sky", &px);
}

/// The physical sky (default) seen upwards at noon (blue zenith) and at
/// sunset (warm towards the sun at the horizon, bluer away from it).
#[test]
fn n_physical_sky() {
    let aspect = W as f32 / H as f32;
    let mut r = renderer(W, H);
    demo::spheres(&mut r);
    let up = demo::camera(Vec3::new(0.0, 1.5, 6.0), Vec3::new(0.0, 6.0, 0.0), aspect);
    setup(&mut r, up, demo::noon_sun(), 15.0);
    let noon = capture(&mut r, W, H);
    let zenith = mean(&noon, 0, 0, W, 20);
    assert!(zenith[2] > zenith[0] + 30.0, "blue zenith: {zenith:?}");
    check("n_sky_noon", &noon);
    let sunset = Sun::from_angles(270.0, 1.0);
    let west = demo::camera(Vec3::new(0.0, 1.5, 0.0), Vec3::new(-10.0, 3.0, 0.0), aspect);
    setup(&mut r, west, sunset, 11.0);
    settle(&mut r);
    let towards = capture(&mut r, W, H);
    check("n_sky_sunset", &towards);
    let horizon = mean(&towards, W / 2 - 40, H / 2 + 20, W / 2 + 40, H / 2 + 40);
    assert!(horizon[0] > horizon[2], "warm sunset horizon: {horizon:?}");
}

/// The pond with a red box and a tree on its far shore: the planar
/// reflection shows the box upside down where its mirror image projects,
/// from two camera positions (a reflection that slid with the camera would
/// miss the second).
#[test]
fn o_pond_reflection() {
    let mut r = renderer(W, H);
    demo::pond(&mut r);
    let mut cube = MeshData::default();
    cube.add_box(Vec3::new(-0.5, 0.0, -0.5), Vec3::new(0.5, 1.0, 0.5));
    let cube = r.add_mesh(&cube.mesh()).expect("box");
    let red = r.add_material(&Material {
        base_color: [0.7, 0.04, 0.03, 1.0],
        ..Default::default()
    });
    let at = Vec3::new(-0.8, 0.0, -3.4);
    r.add_item(cube, red, &[Mat4::from_translation(at)]);
    let lods = demo::plant_lods(&PlantShape::tree(), 4);
    let mats = demo::plant_materials(&mut r, Vec3::new(0.16, 0.3, 0.07), 6);
    demo::add_plants(
        &mut r,
        &lods,
        &mats,
        [20.0, 45.0, f32::INFINITY],
        &[Mat4::from_translation(Vec3::new(2.5, 0.0, -4.0))],
    );
    r.set_time(3.0);
    let aspect = W as f32 / H as f32;
    for (name, eye) in [
        ("o_pond_reflection_a", Vec3::new(0.5, 1.2, 6.5)),
        ("o_pond_reflection_b", Vec3::new(-3.0, 1.6, 5.5)),
    ] {
        let cam = demo::camera(eye, Vec3::new(-0.5, 0.0, -1.0), aspect);
        setup(&mut r, cam, demo::afternoon_sun(), 15.0);
        let px = capture(&mut r, W, H);
        // The box's mirror image about the water (y = -0.04): its middle
        // at y = -0.58.
        let mirrored = r.project(at + Vec3::new(0.0, -0.58, 0.0)).expect("in view");
        let (x, y) = (mirrored.x as u32, mirrored.y as u32);
        let c = mean(&px, x - 2, y - 2, x + 3, y + 3);
        assert!(
            c[0] > c[1] + 15.0 && c[0] > c[2] + 15.0,
            "{name}: red reflection {c:?}"
        );
        check(name, &px);
    }
}

/// Bloom on the garden lamps at night: a halo next to a lamp that is not
/// there without bloom.
#[test]
fn p_bloom_night() {
    let mut r = renderer(W, H);
    let lights = demo::garden(&mut r);
    r.set_lights(&lights);
    setup(
        &mut r,
        demo::garden_camera(W as f32 / H as f32),
        demo::night_sun(),
        1.5,
    );
    // Stronger than the default (0.04) so the halo is unmistakable.
    r.set_bloom(0.15);
    // The post lamp by the pond stands against dark lawn and hedge.
    let lamp = r
        .project(Vec3::new(0.9, 1.0, 6.0))
        .expect("post lamp in view");
    let ring = |px: &[u8]| {
        let (x, y) = (lamp.x as u32, lamp.y as u32);
        mean(px, x - 14, y - 14, x + 15, y + 15)
    };
    let with = capture(&mut r, W, H);
    r.set_bloom(0.0);
    let without = capture(&mut r, W, H);
    let (a, b) = (ring(&with), ring(&without));
    assert!(a[0] > b[0] + 4.0, "halo: {a:?} with bloom, {b:?} without");
    check("p_bloom_night", &with);
}

/// FXAA without MSAA: along the house's silhouettes it adds intermediate
/// shades (anti-aliased edges) without blurring flat areas.
#[test]
fn q_fxaa() {
    let base = Quality {
        msaa: false,
        render_scale: 1.0,
        ..Quality::HIGH
    };
    let mut r = renderer(W, H);
    demo::house(&mut r);
    setup(
        &mut r,
        demo::house_camera(W as f32 / H as f32),
        demo::noon_sun(),
        15.0,
    );
    let mut shots = Vec::new();
    for (name, fxaa) in [("q_fxaa_off", false), ("q_fxaa_on", true)] {
        r.set_quality(Quality { fxaa, ..base });
        let px = capture(&mut r, W, H);
        check(name, &px);
        shots.push(px);
    }
    let changed = shots[0]
        .chunks(4)
        .zip(shots[1].chunks(4))
        .filter(|(a, b)| a.iter().zip(b.iter()).any(|(p, q)| p.abs_diff(*q) > 12))
        .count();
    // Edges only: some pixels change, most do not.
    assert!(
        changed > 200 && changed < (W * H / 10) as usize,
        "{changed} pixels changed"
    );
}

/// Macro variation on the lawn: large-scale brightness differences appear
/// (block means spread) where the plain material is uniform.
#[test]
fn r_macro_variation() {
    let aspect = W as f32 / H as f32;
    let mut spreads = Vec::new();
    for variation in [0.0, 1.0] {
        let mut r = renderer(W, H);
        let mut field = MeshData::default();
        field.add_box(Vec3::new(-60.0, -0.1, -60.0), Vec3::new(60.0, 0.0, 60.0));
        let field = r.add_mesh(&field.mesh()).expect("field");
        let lawn = r.add_material(&Material {
            base_color: [0.08, 0.16, 0.03, 1.0],
            roughness: 0.95,
            projection: visioncraft_render::Projection::Triplanar { scale_m: 2.0 },
            variation,
            ..Default::default()
        });
        r.add_item(field, lawn, &[Mat4::IDENTITY]);
        let cam = demo::camera(
            Vec3::new(0.0, 6.0, 20.0),
            Vec3::new(0.0, 0.0, -10.0),
            aspect,
        );
        setup(&mut r, cam, demo::afternoon_sun(), 14.7);
        let px = capture(&mut r, W, H);
        let blocks: Vec<f32> = (0..8)
            .map(|i| mean(&px, i * 60, 200, i * 60 + 60, 260)[1])
            .collect();
        let max = blocks.iter().cloned().fold(f32::MIN, f32::max);
        let min = blocks.iter().cloned().fold(f32::MAX, f32::min);
        spreads.push(max - min);
        if variation > 0.0 {
            check("r_macro_variation", &px);
        }
    }
    // The variation is subtle on purpose (scene.wgsl `macro_variation`, two thirds of its first
    // strength): a spread of about 4 levels of 255 at full variation, against 0.5 without.
    assert!(spreads[1] > spreads[0] + 2.5, "block spread {spreads:?}");
}

/// An orthographic plan view of the garden: shadows work (the house's
/// shadow falls to the north-east of it), no haze, LOD by view height.
#[test]
fn s_plan_view() {
    let mut r = renderer(W, H);
    demo::garden(&mut r);
    r.set_time(2.0);
    setup(
        &mut r,
        demo::garden_plan_camera(W as f32 / H as f32),
        demo::afternoon_sun(),
        14.7,
    );
    let px = capture(&mut r, W, H);
    let at = |p: Vec3| {
        let q = r.project(p).expect("in view");
        mean(
            &px,
            q.x as u32 - 2,
            q.y as u32 - 2,
            q.x as u32 + 3,
            q.y as u32 + 3,
        )
    };
    let shadow = at(Vec3::new(6.0, 0.0, -4.5));
    let lit = at(Vec3::new(-6.5, 0.0, -1.0));
    assert!(
        lit[1] > shadow[1] + 20.0,
        "lit lawn {lit:?}, house shadow {shadow:?}"
    );
    check("s_plan_view", &px);
}

/// An orthographic elevation (side-on) of the house: a plain sky backdrop,
/// the brick facade, shadows.
#[test]
fn t_elevation_view() {
    let mut r = renderer(W, H);
    demo::garden(&mut r);
    r.set_time(2.0);
    setup(
        &mut r,
        demo::garden_elevation_camera(W as f32 / H as f32),
        demo::afternoon_sun(),
        14.7,
    );
    let px = capture(&mut r, W, H);
    let left = mean(&px, 0, 0, 20, 10);
    let right = mean(&px, W - 20, 0, W, 10);
    let d = (0..3)
        .map(|i| (left[i] - right[i]).abs())
        .fold(0.0, f32::max);
    assert!(d < 3.0, "the backdrop is one colour: {left:?} {right:?}");
    let wall = r.project(Vec3::new(-3.8, 1.6, 3.5)).expect("wall in view");
    let c = mean(
        &px,
        wall.x as u32 - 3,
        wall.y as u32 - 3,
        wall.x as u32 + 3,
        wall.y as u32 + 3,
    );
    assert!(c[0] > c[2] + 15.0, "brick facade {c:?}");
    check("t_elevation_view", &px);
}

/// Linear scene luminance behind an output pixel, by inverting the tone map
/// (AgX on grey, bisection) for a near-neutral surface.
fn scene_luminance(c: [f32; 3]) -> f32 {
    let decode = |v: f32| {
        let v = v / 255.0;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    let target = 0.2126 * decode(c[0]) + 0.7152 * decode(c[1]) + 0.0722 * decode(c[2]);
    let (mut lo, mut hi) = (1e-6f32, 100.0f32);
    for _ in 0..60 {
        let mid = (lo * hi).sqrt();
        if visioncraft_render::tonemap::agx(Vec3::splat(mid)).y < target {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    lo
}

/// Open shade at noon under the physical sky: a white wall facing away from
/// the sun sits 1.5 to 3 stops below the sunlit side (sky light plus the
/// light the ground bounces), not five.
#[test]
fn u_open_shade_ratio() {
    let mut r = renderer(W, H);
    let mut ground = MeshData::default();
    ground.add_box(Vec3::new(-40.0, -0.1, -40.0), Vec3::new(40.0, 0.0, 40.0));
    let ground = r.add_mesh(&ground.mesh()).expect("ground");
    let grass = r.add_material(&Material {
        base_color: [0.2, 0.2, 0.2, 1.0],
        roughness: 0.95,
        ..Default::default()
    });
    r.add_item(ground, grass, &[Mat4::IDENTITY]);
    r.set_ground(Some(visioncraft_render::Ground {
        color: [0.2, 0.2, 0.2],
        variation: 0.0,
        ..Default::default()
    }));
    let mut block = MeshData::default();
    block.add_box(Vec3::new(-3.0, 0.0, -3.0), Vec3::new(3.0, 6.0, 3.0));
    let block = r.add_mesh(&block.mesh()).expect("block");
    let white = r.add_material(&Material {
        base_color: [0.8, 0.8, 0.8, 1.0],
        roughness: 0.9,
        ..Default::default()
    });
    r.add_item(block, white, &[Mat4::IDENTITY]);
    // Sun from the south-south-east, high: the south face (+Z) is lit, the
    // west face (-X) in open shade.
    let aspect = W as f32 / H as f32;
    let cam = demo::camera(
        Vec3::new(-14.0, 3.0, 14.0),
        Vec3::new(0.0, 3.0, 0.0),
        aspect,
    );
    setup(&mut r, cam, Sun::from_angles(160.0, 60.0), 15.0);
    let px = capture(&mut r, W, H);
    let face = |p: Vec3| {
        let q = r.project(p).expect("face in view");
        scene_luminance(mean(
            &px,
            q.x as u32 - 4,
            q.y as u32 - 4,
            q.x as u32 + 5,
            q.y as u32 + 5,
        ))
    };
    let lit = face(Vec3::new(0.0, 3.5, 3.0));
    let shade = face(Vec3::new(-3.0, 3.5, 0.0));
    let stops = (lit / shade).log2();
    eprintln!("sunlit {lit}, shade {shade}: {stops:.2} stops");
    assert!(
        (1.5..=3.0).contains(&stops),
        "{stops:.2} stops between sun and open shade"
    );
    check("u_open_shade", &px);
}

/// A tree drawn as its impostor shadows the ground away from the sun, and not the ground on
/// its sunny side: its side view used to be cast from a card facing the sun, tilted, so the
/// trunk's shadow began metres towards the sun and fell on a hedge in front of the tree.
#[test]
fn impostor_shadow_stays_behind_the_tree() {
    let mut r = renderer(W, H);
    let mut ground = MeshData::default();
    ground.add_box(Vec3::new(-40.0, -0.1, -40.0), Vec3::new(40.0, 0.0, 40.0));
    let ground = r.add_mesh(&ground.mesh()).expect("ground");
    let grey = r.add_material(&Material {
        base_color: [0.2, 0.2, 0.2, 1.0],
        roughness: 0.95,
        ..Default::default()
    });
    r.add_item(ground, grey, &[Mat4::IDENTITY]);
    // A tree 9 m tall, an impostor from 1 m on.
    let tree = demo::plant_lods(&PlantShape::tree(), 42);
    let mats = demo::plant_materials(&mut r, Vec3::new(0.16, 0.30, 0.07), 5);
    demo::add_plants_with_impostor(
        &mut r,
        &tree,
        &mats,
        [0.5, 1.0, 300.0],
        &[Mat4::from_scale(Vec3::splat(2.0))],
    );
    let aspect = W as f32 / H as f32;
    let cam = demo::camera(Vec3::new(25.0, 18.0, 0.0), Vec3::ZERO, aspect);
    // Sun from the south (+Z), 55 degrees up.
    setup(&mut r, cam, Sun::from_angles(180.0, 55.0), 15.0);
    settle(&mut r);
    let px = capture(&mut r, W, H);
    let at = |p: Vec3| {
        let q = r.project(p).expect("in view");
        scene_luminance(mean(
            &px,
            q.x as u32 - 2,
            q.y as u32 - 2,
            q.x as u32 + 3,
            q.y as u32 + 3,
        ))
    };
    let open = at(Vec3::new(6.0, 0.0, 1.5));
    let sunny_side = at(Vec3::new(0.0, 0.0, 1.5));
    let behind = at(Vec3::new(0.0, 0.0, -4.5));
    eprintln!("open {open}, sunny side {sunny_side}, behind {behind}");
    assert!(
        sunny_side > 0.85 * open,
        "sunny side {sunny_side} vs {open}"
    );
    assert!(behind < 0.6 * open, "behind {behind} vs {open}");
}

/// The linear scene luminance of the pixels of row `y` between two columns.
fn row_luminance(px: &[u8], w: u32, y: u32, x0: u32, x1: u32) -> Vec<f32> {
    (x0..x1)
        .map(|x| {
            let i = ((y * w + x) * 4) as usize;
            scene_luminance([px[i] as f32, px[i + 1] as f32, px[i + 2] as f32])
        })
        .collect()
}

/// One row across the pole's shadow (`row`: its scene luminance, the shadow near its middle):
/// the shadow level (the row's darkest pixel), the lit level (the median of the open ground
/// 60..120 px to both sides of it) and, on each of the two edges round that darkest pixel, how
/// many of the pixels within 60 px of it lie strictly between a tenth and nine tenths of the
/// way from the shadow to the lit ground: the penumbra's band.
fn across(row: &[f32]) -> (f32, f32, [usize; 2]) {
    let core = row
        .iter()
        .enumerate()
        .min_by(|a, b| a.1.total_cmp(b.1))
        .map_or(0, |(i, _)| i);
    assert!(
        core >= 120 && core + 121 < row.len(),
        "the shadow near the row's middle: {core} of {}",
        row.len()
    );
    let mut open: Vec<f32> = row[core - 120..core - 60]
        .iter()
        .chain(&row[core + 61..core + 121])
        .copied()
        .collect();
    open.sort_by(f32::total_cmp);
    let lit = 0.5 * (open[open.len() / 2 - 1] + open[open.len() / 2]);
    let dark = row[core];
    let in_band = |l: f32| {
        let t = (l - dark) / (lit - dark);
        t > 0.1 && t < 0.9
    };
    let band = [
        row[core - 60..core].iter().filter(|l| in_band(**l)).count(),
        row[core + 1..core + 61]
            .iter()
            .filter(|l| in_band(**l))
            .count(),
    ];
    (dark, lit, band)
}

/// The sun's shadow filter (`Quality::shadow_filter`): a thin pole's shadow on flat ground has
/// the penumbra asked for, from the filter alone, and the lit ground stays even. Across the
/// shadow, on five rows through its middle (the 16-tap disk is turned per pixel, so one row's
/// count is a pixel or two off): the shadow level is the row's darkest pixel, the lit level
/// the median of the open ground 60..120 px to both sides of it, and the band is the pixels
/// within 60 px of the darkest pixel that lie strictly between a tenth and nine tenths of the
/// way from the shadow to the lit ground. Few with one comparison tap (`Hard`), more with the
/// 3x3 grid, at least as many again with the 16-tap disk (the only kernel that takes a radius,
/// never narrower than 1.5 texels), more the wider its radius; it leaves at least three band
/// pixels on each of the shadow's two edges. And on a lit patch of the ground away from the
/// pole, every row's mean luminance differs from the mean of its two neighbouring rows by at
/// most 2 % (a filter that shades a lit slope shows stripes), for `Hard` too.
#[test]
fn pole_shadow_penumbra() {
    let (w, h) = (1920, 1080);
    let pcf16 = |radius_m| ShadowFilter::Pcf { taps: 16, radius_m };
    // (name, filter): HIGH's 9-tap grid (a radius changes nothing there), and the 16-tap disk
    // at the presets' radius and at a wider one.
    let filters = [
        ("hard", ShadowFilter::Hard),
        ("pcf9", Quality::HIGH.shadow_filter),
        ("pcf16", pcf16(0.03)),
        ("pcf16_r0.1", pcf16(0.1)),
    ];
    let eye = Vec3::new(0.0, 1.7, -10.0);
    // Per filter: its name, the band per row (both edges, and the narrower one), and the row
    // of the lit patch whose mean is furthest off its neighbours, with how far (per cent).
    let measured = filters.map(|(name, filter)| {
        let mut r = renderer(w, h);
        r.set_quality(Quality {
            shadow_filter: filter,
            ..Quality::HIGH
        });
        // Flat grey ground and a 0.1 m x 0.1 m x 4 m pole on it.
        let mut ground = MeshData::default();
        ground.add_box(Vec3::new(-40.0, -0.1, -40.0), Vec3::new(40.0, 0.0, 40.0));
        let ground = r.add_mesh(&ground.mesh()).expect("ground");
        let grey = r.add_material(&Material {
            base_color: [0.2, 0.2, 0.2, 1.0],
            roughness: 0.95,
            ..Default::default()
        });
        r.add_item(ground, grey, &[Mat4::IDENTITY]);
        r.set_ground(Some(visioncraft_render::Ground {
            color: [0.2, 0.2, 0.2],
            variation: 0.0,
            ..Default::default()
        }));
        let mut pole = MeshData::default();
        pole.add_box(Vec3::new(-0.05, 0.0, -0.05), Vec3::new(0.05, 4.0, 0.05));
        let pole = r.add_mesh(&pole.mesh()).expect("pole");
        r.add_item(pole, grey, &[Mat4::IDENTITY]);
        // The sun low in the south (+Z, 30 degrees up): the pole's shadow runs 6.9 m towards
        // -Z. The camera is 10 m from the pole at eye height, past the shadow's end, looking
        // back along the shadow (the sun out of frame, above it): the shadow runs down the
        // middle of the picture, so a row crosses both its edges.
        let cam = demo::camera(eye, Vec3::new(0.0, 0.0, -4.0), w as f32 / h as f32);
        setup(&mut r, cam, Sun::from_angles(180.0, 30.0), 13.5);
        settle(&mut r);
        let px = capture(&mut r, w, h);
        write_png(
            &out_dir().join(format!("pole_shadow_{name}.png")),
            &px,
            w,
            h,
        );
        let mid = r
            .project(Vec3::new(0.0, 0.0, -4.0))
            .expect("the shadow's middle in view");
        let (cx, cy) = (mid.x as u32, mid.y as u32);
        let mut band = [0.0; 2];
        let mut levels = (0.0, 0.0);
        for y in cy - 2..=cy + 2 {
            let row = row_luminance(&px, w, y, cx - 200, cx + 200);
            let (dark, lit, on_edge) = across(&row);
            band[0] += (on_edge[0] + on_edge[1]) as f32;
            band[1] += on_edge[0].min(on_edge[1]) as f32;
            levels = (levels.0 + dark, levels.1 + lit);
        }
        let band = band.map(|b| b / 5.0);
        let levels = (levels.0 / 5.0, levels.1 / 5.0);
        // The lit patch: columns 200..400, from 50 px below the horizon (where a point at eye
        // height far away ahead of the camera appears) to the bottom of the picture.
        let horizon = r
            .project(eye + Vec3::new(0.0, 0.0, 1.0e5))
            .expect("the horizon in view")
            .y as u32;
        let first = horizon + 50;
        let means: Vec<f32> = (first..h)
            .map(|y| {
                let row = row_luminance(&px, w, y, 200, 400);
                row.iter().sum::<f32>() / row.len() as f32
            })
            .collect();
        let (jump, row) = (1..means.len() - 1)
            .map(|i| {
                let neighbours = 0.5 * (means[i - 1] + means[i + 1]);
                (
                    100.0 * (means[i] - neighbours).abs() / neighbours,
                    first + i as u32,
                )
            })
            .max_by(|a, b| a.0.total_cmp(&b.0))
            .expect("rows in the patch");
        eprintln!(
            "{name}: band {:.1} px per row ({:.1} on its narrower edge); shadow {:.1}, lit {:.1}; \
             lit patch: row {row} is {jump:.2} % off its neighbours",
            band[0], band[1], levels.0, levels.1
        );
        (name, band, jump, row)
    });
    for (name, _, jump, row) in measured {
        assert!(
            jump <= 2.0,
            "{name}: the lit patch's row {row} is {jump:.2} % off its neighbours"
        );
    }
    let [hard, pcf9, pcf16, wide] = measured;
    assert!(
        hard.1[0] < pcf9.1[0],
        "hard {} < pcf9 {} band pixels per row",
        hard.1[0],
        pcf9.1[0]
    );
    assert!(
        wide.1[0] > pcf16.1[0],
        "pcf16 at 0.1 m {} > pcf16 at 0.03 m {} band pixels per row",
        wide.1[0],
        pcf16.1[0]
    );
    assert!(
        pcf16.1[1] >= 3.0,
        "pcf16: {} band pixels per row on its narrower edge",
        pcf16.1[1]
    );
    assert!(
        pcf16.1[0] >= pcf9.1[0],
        "pcf16 {} < pcf9 {} band pixels per row: the disk is softer than the grid",
        pcf16.1[0],
        pcf9.1[0]
    );
}

/// PCSS hardens at the contact (`Quality::shadow_filter`, `ShadowFilter::Pcss`): the pole
/// scene with an 8 m pole, so its shadow runs 13.9 m, and the sun 30 degrees up. The penumbra
/// of a point `s` metres from the pole's foot belongs to the pole at height `s * tan(30)`,
/// `s / cos(30)` away along the light: 0.58 m at half a metre, 6.9 m at six, so millimetres of
/// penumbra at the contact and the sun's disc times 6.9 m (6 cm, 6 texels of the cascade)
/// further on. The camera looks straight down from 7.5 m over the middle of the ground between
/// the two rows, 0.5 m and 6 m from the foot: both are the same distance from it and in the same
/// cascade, so a band in pixels is the same band in the world on either row (same measurement as
/// `pole_shadow_penumbra`: five rows, the pixels between a tenth and nine tenths of the way
/// from the shadow to the lit ground, both edges). With PCSS the band at the contact is
/// under two thirds of the one 6 m from the foot (a plain disk at the widest radius, 6 texels on
/// both rows, reads about the same on each), and that one is at least 4 px per row; with the
/// plain 16-tap disk at the presets' radius the two differ by at most 2 px (it does not
/// harden). And
/// the lit ground is even for both: every row of a patch away from the shadow within 2 % of its
/// neighbours (a blocker search that takes the ground for its own occluder shows as grain).
#[test]
fn pcss_hardens_at_the_contact() {
    let (w, h) = (1920, 1080);
    let (contact_m, far_m) = (0.5, 6.0);
    // (name, filter): PCSS at its default radius, and the plain disk that does not harden.
    let filters = [
        (
            "pcss",
            ShadowFilter::Pcss {
                max_radius_m: DEFAULT_PCSS_MAX_RADIUS_M,
            },
        ),
        (
            "pcf16",
            ShadowFilter::Pcf {
                taps: 16,
                radius_m: 0.03,
            },
        ),
    ];
    // Per filter: the band per row (both edges, and the narrower one) on each of the two rows.
    let measured = filters.map(|(name, filter)| {
        let mut r = renderer(w, h);
        r.set_quality(Quality {
            shadow_filter: filter,
            ..Quality::HIGH
        });
        let mut ground = MeshData::default();
        ground.add_box(Vec3::new(-40.0, -0.1, -40.0), Vec3::new(40.0, 0.0, 40.0));
        let ground = r.add_mesh(&ground.mesh()).expect("ground");
        let grey = r.add_material(&Material {
            base_color: [0.2, 0.2, 0.2, 1.0],
            roughness: 0.95,
            ..Default::default()
        });
        r.add_item(ground, grey, &[Mat4::IDENTITY]);
        r.set_ground(Some(visioncraft_render::Ground {
            color: [0.2, 0.2, 0.2],
            variation: 0.0,
            ..Default::default()
        }));
        let mut pole = MeshData::default();
        pole.add_box(Vec3::new(-0.05, 0.0, -0.05), Vec3::new(0.05, 8.0, 0.05));
        let pole = r.add_mesh(&pole.mesh()).expect("pole");
        r.add_item(pole, grey, &[Mat4::IDENTITY]);
        // The sun low in the south (+Z, 30 degrees up): the shadow runs towards -Z, 13.9 m.
        // The camera straight down over the middle of the two rows, looking at the ground
        // under it (screen right is -X), so both rows are the same distance from it.
        let mid = 0.5 * (contact_m + far_m);
        let eye = Vec3::new(0.0, 7.5, -mid);
        let cam = (
            Mat4::look_at_rh(eye, Vec3::new(0.0, 0.0, -mid), Vec3::Z),
            Mat4::perspective_rh(50f32.to_radians(), w as f32 / h as f32, 0.1, 1000.0),
            eye,
        );
        setup(&mut r, cam, Sun::from_angles(180.0, 30.0), 13.5);
        settle(&mut r);
        let px = capture(&mut r, w, h);
        write_png(&out_dir().join(format!("pcss_pole_{name}.png")), &px, w, h);
        // The first and last row of the two (screen up is +Z: the foot of the pole, at z = 0,
        // is beyond the row 0.5 m from it).
        let mut rows = (u32::MAX, 0);
        let band = [contact_m, far_m].map(|s| {
            let at = r
                .project(Vec3::new(0.0, 0.0, -s))
                .expect("the shadow in view");
            let (cx, cy) = (at.x as u32, at.y as u32);
            rows = (rows.0.min(cy), rows.1.max(cy));
            let mut band = [0.0; 2];
            for y in cy - 2..=cy + 2 {
                let row = row_luminance(&px, w, y, cx - 200, cx + 200);
                let (_, _, on_edge) = across(&row);
                band[0] += (on_edge[0] + on_edge[1]) as f32;
                band[1] += on_edge[0].min(on_edge[1]) as f32;
            }
            band.map(|b| b / 5.0)
        });
        eprintln!(
            "{name}: band {:.1} px per row ({:.1} on its narrower edge) {contact_m} m from the \
             foot, {:.1} ({:.1}) {far_m} m from it",
            band[0][0], band[0][1], band[1][0], band[1][1]
        );
        // The lit patch: columns 200..400, the rows between the two, clear of the ends of
        // that stretch (at the foot of the shadow stands the pole itself).
        let (first, last) = (rows.0 + 60, rows.1 - 60);
        let means: Vec<f32> = (first..last)
            .map(|y| {
                let row = row_luminance(&px, w, y, 200, 400);
                row.iter().sum::<f32>() / row.len() as f32
            })
            .collect();
        let (jump, row) = (1..means.len() - 1)
            .map(|i| {
                let neighbours = 0.5 * (means[i - 1] + means[i + 1]);
                (
                    100.0 * (means[i] - neighbours).abs() / neighbours,
                    first + i as u32,
                )
            })
            .max_by(|a, b| a.0.total_cmp(&b.0))
            .expect("rows in the patch");
        eprintln!("{name}: lit patch: row {row} is {jump:.2} % off its neighbours");
        (name, band, jump, row)
    });
    for (name, _, jump, row) in measured {
        assert!(
            jump <= 2.0,
            "{name}: the lit patch's row {row} is {jump:.2} % off its neighbours"
        );
    }
    let [pcss, pcf] = measured;
    let [contact, far] = pcss.1;
    // Under two thirds: a plain disk at the widest radius reads about the same on both rows.
    assert!(
        contact[0] * 1.5 < far[0],
        "pcss: {:?} px per row at the contact, {:?} 6 m from the foot: it does not harden",
        contact,
        far
    );
    assert!(far[0] >= 4.0, "pcss: {far:?} px per row 6 m from the foot");
    let [contact, far] = pcf.1;
    assert!(
        (contact[0] - far[0]).abs() <= 2.0,
        "pcf16: {contact:?} px per row at the contact vs {far:?} 6 m from the foot: the plain \
         disk hardens"
    );
}

/// A wall's shadow stays attached to its base (`Quality::shadow_filter`): a 4 m wide, 2 m high,
/// 0.2 m thick wall on flat ground 40 m away (the far cascade) and the sun 15 degrees up
/// behind it, so its shadow runs 7.5 m towards the camera. The camera is 10 m up, so a screen
/// row is 17 cm of ground at the wall (at eye height it would be 0.7 m). The ground just in
/// front of the base lies in that shadow's umbra: the rows 1 to 3 pixels below the wall's
/// bottom edge on screen (the base's own row may blend wall and ground through MSAA) are at
/// most 40 % as bright as lit ground as far aside again, with ULTRA's 16-tap disk and with
/// HIGH's 9-tap grid. With the disk on HIGH's maps too (`view.render`'s `quality: "high"` with
/// `shadow_filter: "pcf16"`, 9 cm texels in the far cascade), the row next to the base may be
/// 50 %: a disk of `r` metres spreads over the ground as `r / sin(elevation)`, 0.52 m there, so
/// its taps reach past the wall's foot into lit ground and that one row is a penumbra (43 %).
/// A filter that slackens every tap by the worst-case slope, `r * tan(theta)` (50 cm towards
/// the light there), lets the wall's stored depth past the taps away from the light and suns
/// that row (64 %) and the base's own row.
/// Only `high_pcf16` can catch that detachment: `ultra`'s disk is 1.5 texels of 4.5 cm there,
/// within the wall's clearance, and `high` runs the unchanged 9-tap grid; both are controls
/// that the shadow stays dark at the base with every preset.
/// PCSS on HIGH's maps (`high_pcss`, `ShadowFilter::Pcss`) reads as `ultra` and `high` do
/// again, 34 %, where at most 40 % may pass: its penumbra is the receiver's distance to its
/// blockers times the sun's disc, millimetres where the ground lies against the wall (its
/// disk's floor, half a texel, stays under the wall's foot), so its disk does not reach into lit
/// ground as pcf16's 1.5 texels do (43 %); further from the wall, where the umbra is, it is no
/// lighter.
#[test]
fn wall_base_keeps_its_shadow() {
    let (w, h) = (1920, 1080);
    // (name, quality, the most the row next to the base may be of lit ground, in per cent).
    let filters = [
        ("ultra", Quality::ULTRA, 40.0),
        ("high", Quality::HIGH, 40.0),
        (
            "high_pcf16",
            Quality {
                shadow_filter: Quality::ULTRA.shadow_filter,
                ..Quality::HIGH
            },
            50.0,
        ),
        (
            "high_pcss",
            Quality {
                shadow_filter: ShadowFilter::Pcss {
                    max_radius_m: DEFAULT_PCSS_MAX_RADIUS_M,
                },
                ..Quality::HIGH
            },
            40.0,
        ),
    ];
    for (name, quality, next_to_the_base) in filters {
        let mut r = renderer(w, h);
        r.set_quality(quality);
        let mut ground = MeshData::default();
        ground.add_box(Vec3::new(-80.0, -0.1, -80.0), Vec3::new(80.0, 0.0, 120.0));
        let ground = r.add_mesh(&ground.mesh()).expect("ground");
        let grey = r.add_material(&Material {
            base_color: [0.2, 0.2, 0.2, 1.0],
            roughness: 0.95,
            ..Default::default()
        });
        r.add_item(ground, grey, &[Mat4::IDENTITY]);
        r.set_ground(Some(visioncraft_render::Ground {
            color: [0.2, 0.2, 0.2],
            variation: 0.0,
            ..Default::default()
        }));
        let mut box_ = MeshData::default();
        box_.add_box(Vec3::new(-2.0, 0.0, 39.9), Vec3::new(2.0, 2.0, 40.1));
        // The wall's face towards the camera is dark (it is in the shade anyway), so that where
        // MSAA blends it into the base's own row it can only darken that row.
        let wall = r.add_mesh(&box_.mesh()).expect("wall");
        let dark = r.add_material(&Material {
            base_color: [0.05, 0.05, 0.05, 1.0],
            roughness: 0.9,
            ..Default::default()
        });
        r.add_item(wall, dark, &[Mat4::IDENTITY]);
        // The wall 40 m straight ahead, the camera 10 m up; the sun low in the south (+Z),
        // behind it.
        let eye = Vec3::new(0.0, 10.0, 0.0);
        let cam = demo::camera(eye, Vec3::new(0.0, 1.0, 40.0), w as f32 / h as f32);
        setup(&mut r, cam, Sun::from_angles(180.0, 15.0), 12.5);
        settle(&mut r);
        let px = capture(&mut r, w, h);
        write_png(&out_dir().join(format!("wall_base_{name}.png")), &px, w, h);
        // Screen columns: the ground under the middle two metres of the wall, and lit ground
        // from 6 to 10 m to each side of it. (Looking down +Z, screen x runs opposite to world
        // x.)
        let x = |world_x: f32| r.project(Vec3::new(world_x, 0.0, 39.9)).expect("in view").x as u32;
        let span = |a: f32, b: f32| {
            let (a, b) = (x(a), x(b));
            (a.min(b), a.max(b))
        };
        let (left, right) = span(-1.0, 1.0);
        let (far_left, near_left) = span(-10.0, -6.0);
        let (near_right, far_right) = span(6.0, 10.0);
        let base = r.project(Vec3::new(0.0, 0.0, 39.9)).expect("in view").y as u32;
        eprintln!("{name}: the wall's base is at row {base}; ground columns {left}..{right}");
        for dy in 1..=3 {
            let y = base + dy;
            let mean = |x0: u32, x1: u32| {
                let row = row_luminance(&px, w, y, x0, x1);
                row.iter().sum::<f32>() / row.len() as f32
            };
            let shade = mean(left, right);
            let lit = 0.5 * (mean(far_left, near_left) + mean(near_right, far_right));
            let share = 100.0 * shade / lit;
            let most = if dy == 1 { next_to_the_base } else { 40.0 };
            eprintln!(
                "{name}: row {y} ({dy} px below the base): in the shadow {shade:.3}, lit {lit:.3}: {share:.0} % (at most {most:.0})"
            );
            assert!(
                share <= most,
                "{name}: row {y}, {dy} px below the base, is {share:.0} % of the lit ground (at most {most:.0})"
            );
        }
    }
}

/// A white wall on a green lawn after sunset (physical sky): lit by the
/// twilight sky and the little the lawn bounces, it reads neutral to cool,
/// never green (the ground below the horizon used to take a daylight sky
/// model extrapolated below the horizon, ten times the real twilight).
#[test]
fn u_twilight_white_wall_is_not_green() {
    let mut r = renderer(W, H);
    let lawn = [0.10, 0.17, 0.08];
    let mut ground = MeshData::default();
    ground.add_box(Vec3::new(-40.0, -0.1, -40.0), Vec3::new(40.0, 0.0, 40.0));
    let ground = r.add_mesh(&ground.mesh()).expect("ground");
    let grass = r.add_material(&Material {
        base_color: [lawn[0], lawn[1], lawn[2], 1.0],
        roughness: 0.95,
        ..Default::default()
    });
    r.add_item(ground, grass, &[Mat4::IDENTITY]);
    r.set_ground(Some(visioncraft_render::Ground {
        color: lawn,
        variation: 0.0,
        ..Default::default()
    }));
    let mut block = MeshData::default();
    block.add_box(Vec3::new(-6.0, 0.0, -4.0), Vec3::new(6.0, 6.0, 4.0));
    let block = r.add_mesh(&block.mesh()).expect("block");
    let white = r.add_material(&Material {
        base_color: [0.8, 0.79, 0.76, 1.0],
        roughness: 0.85,
        ..Default::default()
    });
    r.add_item(block, white, &[Mat4::IDENTITY]);
    let aspect = W as f32 / H as f32;
    let cam = demo::camera(
        Vec3::new(16.0, 12.0, 24.0),
        Vec3::new(0.0, 2.5, 0.0),
        aspect,
    );
    for (elevation, ev) in [(-2.5, 8.1), (-5.0, 5.6), (-7.0, 3.8)] {
        setup(&mut r, cam, Sun::from_angles(318.0, elevation), ev);
        settle(&mut r);
        let px = capture(&mut r, W, H);
        for p in [Vec3::new(0.0, 3.0, 4.0), Vec3::new(6.0, 3.0, 0.0)] {
            let q = r.project(p).expect("wall in view");
            let [red, green, blue] = mean(
                &px,
                q.x as u32 - 4,
                q.y as u32 - 4,
                q.x as u32 + 5,
                q.y as u32 + 5,
            );
            eprintln!("sun {elevation} deg, wall at {p}: {red:.0} {green:.0} {blue:.0}");
            assert!(
                green <= red.max(blue) + 2.0,
                "sun {elevation} deg: the wall is green ({red:.0} {green:.0} {blue:.0})"
            );
        }
        if elevation == -5.0 {
            check("u_twilight_wall", &px);
        }
    }
}

/// Clear-day haze as the window sets it (turbidity 2.5: 0.13 / km at the ground thinning over
/// 1.2 km, about 30 km visibility) with farmland round the plot.
fn clear_day(r: &mut Renderer) {
    r.set_atmosphere(&Atmosphere {
        haze: 0.13,
        haze_height_m: 1200.0,
        sun_glow: 0.5,
        clear_m: 0.0,
    });
    r.set_ground(Some(visioncraft_render::Ground {
        color: [0.065, 0.12, 0.035],
        surroundings: visioncraft_render::Surroundings::Fields,
        plot: [-25.0, -25.0, 25.0, 25.0],
        ..Default::default()
    }));
}

/// The garden at dusk, the sun 4 degrees down, exposed as the window's auto exposure does
/// (EV 4.8: the USNO light on open ground, 24 lux, less 1.5 stops for the blue hour): the
/// lawn, house and hedges read in the twilight sky's soft light, not as a black mass.
#[test]
fn aa_dusk_garden() {
    let mut r = renderer(W, H);
    demo::garden(&mut r);
    clear_day(&mut r);
    let aspect = W as f32 / H as f32;
    let cam = demo::camera(Vec3::new(14.0, 3.0, 16.0), Vec3::new(0.0, 0.5, 0.0), aspect);
    setup(&mut r, cam, Sun::from_angles(300.0, -4.0), 4.8);
    settle(&mut r);
    let px = capture(&mut r, W, H);
    let lawn = mean(&px, 0, H - 30, W, H);
    assert!(lawn[1] > 30.0, "the lawn at dusk is black: {lawn:?}");
    check("aa_dusk_garden", &px);
}

/// The garden from 500 m out and 150 m up on a clear day: the ground keeps its colour and
/// contrast for kilometres, fields and woods round the plot, and the horizon is a line where
/// the far, hazed land meets the brighter sky, not a fog wall.
#[test]
fn ab_aerial_500m() {
    let mut r = renderer(W, H);
    demo::garden(&mut r);
    clear_day(&mut r);
    let aspect = W as f32 / H as f32;
    let eye = Vec3::new(-140.0, 146.0, 460.0);
    let cam = demo::camera(eye, Vec3::ZERO, aspect);
    setup(&mut r, cam, demo::afternoon_sun(), 14.7);
    settle(&mut r);
    let px = capture(&mut r, W, H);
    let ahead = Vec3::new(140.0, 0.0, -460.0).normalize();
    let horizon = r.project(eye + ahead * 1e6).expect("horizon in view").y as u32;
    let sky = mean(&px, 0, horizon - 8, W, horizon - 4);
    let land = mean(&px, 0, horizon + 4, W, horizon + 8);
    let lum = |c: [f32; 3]| 0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2];
    assert!(
        lum(sky) > lum(land) + 8.0,
        "no horizon: sky {sky:?}, land {land:?}"
    );
    check("ab_aerial_500m", &px);
}

/// The physical sky's light on open level ground (sun and sky) from daylight through sunset
/// and twilight, against the clear-sky fit of the U.S. Naval Observatory (Janiczek & DeYoung,
/// Circular 171, 1987; `visioncraft_core::sun::daylight_lux`, repeated here: the renderer does
/// not depend on the core). The auto exposure meters with that fit, so the drawn sky must
/// follow it. Measured (2026-11): 1.0-1.3 times USNO by day and to sunset, then brighter
/// through twilight, 1.8 at -2 degrees, 2.2-2.8 at -4..-6, 3.3 at -8 (the night floor,
/// `sky::NIGHT`, takes over below -10). So the twilight sky is not too dark; it errs bright.
/// Within a factor of 3.5 down to -10 degrees. Prints the table.
#[test]
fn n_twilight_sky_light_follows_usno() {
    fn usno(altitude_deg: f32) -> f32 {
        let x = 753.66156f32;
        let h = altitude_deg.to_radians();
        let u = h.sin();
        let s = (x * h.cos() / (x + 1.0)).asin();
        let m = x * (s.cos() - u) + s.cos();
        133_775.0
            * ((-0.21 * m).exp() * u
                + 0.0289 * (-0.042 * m).exp() * (1.0 + (altitude_deg + 90.0) * u / 57.29578))
                .max(0.0)
    }
    let mut r = renderer(64, 36);
    let cam = demo::camera(Vec3::new(0.0, 2.0, 10.0), Vec3::ZERO, 16.0 / 9.0);
    let mut worst = 1.0f32;
    for elevation in [
        30.0, 10.0, 5.0, 2.0, 0.0, -2.0, -4.0, -6.0, -8.0, -10.0, -12.0,
    ] {
        let sun = Sun::from_angles(180.0, elevation);
        setup(&mut r, cam, sun, 10.0);
        settle(&mut r);
        let sky = r.sky_illuminance();
        let lux =
            sky.dot(Vec3::new(0.2126, 0.7152, 0.0722)) + sun.illuminance * sun.direction.y.max(0.0);
        let reference = usno(elevation);
        eprintln!(
            "sun {elevation:>5.1} deg: sky + sun {lux:>10.4} lux (sky rgb {:.4} {:.4} {:.4}), USNO {reference:>10.4}, ratio {:.2}",
            sky.x,
            sky.y,
            sky.z,
            lux / reference
        );
        if elevation >= -10.0 {
            worst = worst.max((lux / reference).max(reference / lux));
        }
    }
    assert!(
        worst < 3.5,
        "the sky's light is off USNO by a factor {worst}"
    );
}

/// Smooth gradients stay smooth on every output format the app uses
/// (`Rgba8Unorm` natively, `Bgra8Unorm` as a browser canvas prefers it,
/// `Rgba8UnormSrgb`), with and without the upscale (MEDIUM renders at 0.75
/// and upscales; HIGH and ULTRA are native with MSAA): a large matte sphere
/// lit by the sun and the sky, and the sky above it, read along vertical
/// lines. Posterisation shows as few distinct levels for the span a line
/// covers, banding as isolated jumps between flat runs.
#[test]
fn gradients_do_not_band_on_any_output_format() {
    // Judges single 8-bit steps, which a software rasteriser places differently.
    if std::env::var_os("VISIONCRAFT_RENDER_ONLY").is_some() {
        return;
    }
    let (device, queue) = gpu();
    let (w, h) = (320, 240);
    for format in [
        wgpu::TextureFormat::Rgba8Unorm,
        wgpu::TextureFormat::Bgra8Unorm,
        wgpu::TextureFormat::Rgba8UnormSrgb,
    ] {
        for (name, quality) in [
            ("medium", Quality::MEDIUM),
            ("high", Quality::HIGH),
            ("ultra", Quality::ULTRA),
        ] {
            let mut r = Renderer::new(device, queue, format);
            r.resize(w, h);
            r.set_quality(quality);
            let mut ball = MeshData::default();
            ball.add_sphere(Vec3::ZERO, 1.0, 96, 48);
            let ball = r.add_mesh(&ball.mesh()).expect("sphere");
            let matte = r.add_material(&Material {
                base_color: [0.55, 0.53, 0.5, 1.0],
                roughness: 0.9,
                ..Default::default()
            });
            r.add_item(ball, matte, &[Mat4::IDENTITY]);
            let cam = demo::camera(
                Vec3::new(0.0, 0.3, 3.2),
                Vec3::new(0.0, 0.3, 0.0),
                w as f32 / h as f32,
            );
            setup(&mut r, cam, Sun::from_angles(210.0, 40.0), 15.0);
            settle(&mut r);
            let mut px = capture(&mut r, w, h);
            if format == wgpu::TextureFormat::Bgra8Unorm {
                px.chunks_mut(4).for_each(|p| p.swap(0, 2));
            }
            write_png(
                &PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
                    .join(format!("reference/gradients_{format:?}_{name}.png")),
                &px,
                w,
                h,
            );
            let at = |x: u32, y: u32, c: usize| px[((y * w + x) * 4) as usize + c] as i32;
            // Down the sphere's lit face, and down the sky beside it.
            for x in [w / 2 + 20, w / 2 - 30, 16] {
                // Split the column at silhouettes (the sphere against the
                // sky and the ground): jumps in any channel no gradient
                // makes; then skip their anti-aliased pixels.
                let step = |y: u32, c: usize| (at(x, y, c) - at(x, y - 1, c)).abs();
                // A jump: much larger than the slope around it (a steep but
                // smooth falloff is no jump).
                let jump = |y: u32, c: usize| {
                    let mut around: Vec<i32> = (y.saturating_sub(4).max(1)..(y + 5).min(h))
                        .filter(|&k| k != y)
                        .map(|k| step(k, c))
                        .collect();
                    around.sort_unstable();
                    step(y, c) > 6 && step(y, c) > around[around.len() / 2] + 4
                };
                let mut cuts = vec![0];
                for y in 1..h {
                    if (0..3).any(|c| jump(y, c)) {
                        cuts.push(y);
                    }
                }
                cuts.push(h);
                // A posterised gradient would be all cuts.
                assert!(
                    cuts.len() <= 2 + 6,
                    "{format:?} {name}: column {x}: {} jumps",
                    cuts.len() - 2
                );
                for c in 0..3 {
                    let line: Vec<i32> = (0..h).map(|y| at(x, y, c)).collect();
                    for pair in cuts.windows(2) {
                        let (a, b) = (pair[0] as usize + 3, pair[1] as usize);
                        if b < a + 24 {
                            continue;
                        }
                        let segment = &line[a..b - 3];
                        let span = segment.iter().max().unwrap() - segment.iter().min().unwrap();
                        let mut levels = segment.to_vec();
                        levels.sort_unstable();
                        levels.dedup();
                        // A dithered gradient visits (nearly) every level it spans.
                        assert!(
                            levels.len() as i32 * 2 > span,
                            "{format:?} {name}: column {x} channel {c}: {} levels over a span of {span}",
                            levels.len()
                        );
                        // No jump stands out from the local slope.
                        let steps: Vec<i32> =
                            segment.windows(2).map(|p| (p[1] - p[0]).abs()).collect();
                        for (i, &step) in steps.iter().enumerate() {
                            let around = &steps[i.saturating_sub(4)..(i + 5).min(steps.len())];
                            let mut sorted = around.to_vec();
                            sorted.sort_unstable();
                            let typical = sorted[sorted.len() / 2];
                            assert!(
                                step <= typical + 4,
                                "{format:?} {name}: column {x} channel {c}: a step of {step} where the slope is {typical}"
                            );
                        }
                    }
                }
            }
        }
    }
}

/// Edge cases the app hits: an empty scene, only overlay lines, 1x1 and
/// zero-sized outputs, every preset.
#[test]
fn empty_and_tiny_scenes_render() {
    for q in [Quality::LOW, Quality::MEDIUM, Quality::HIGH] {
        let mut r = renderer(1, 1);
        r.set_quality(q);
        capture_any(&mut r);
        r.resize(0, 0);
        capture_any(&mut r);
        r.resize(3, 1);
        r.set_overlay_lines(&demo::grid_lines(2, 1.0, [255, 255, 255, 255], 1.0));
        capture_any(&mut r);
        r.set_overlay_lines(&[]);
        r.resize(64, 36);
        capture_any(&mut r);
        let s = r.stats();
        assert_eq!(s.instances, 0);
        let (view, proj, eye) = demo::garden_plan_camera(1.0);
        r.set_camera(view, proj, eye);
        capture_any(&mut r);
    }
}

/// Terrain: rolling hills with four painted layers (lawn, dirt, paving with
/// the dirt in its joints by height blending, rock on slopes) at noon and
/// at a low sun, fading into the infinite ground at its edge.
#[test]
fn v_terrain() {
    let mut r = renderer(W, H);
    demo::terrain(&mut r, false);
    let cam = demo::terrain_camera(W as f32 / H as f32);
    setup(&mut r, cam, demo::noon_sun(), 15.0);
    let noon = capture(&mut r, W, H);
    check("v_terrain_noon", &noon);
    setup(&mut r, cam, demo::golden_sun(), 12.7);
    settle(&mut r);
    let low = capture(&mut r, W, H);
    check("v_terrain_low_sun", &low);
    // Low sun: darker overall, long shadows behind the hills.
    let m = |px: &[u8]| mean(px, 0, H / 2, W, H)[1];
    assert!(
        m(&low) < m(&noon),
        "low sun {} vs noon {}",
        m(&low),
        m(&noon)
    );
}

/// Sculpting replaces chunks often: a 65 x 65 vertex chunk (4225 vertices
/// plus its skirt) must re-upload in a few milliseconds.
#[test]
fn terrain_chunk_replace_is_cheap() {
    let mut r = renderer(64, 36);
    let ids = demo::terrain(&mut r, false);
    let data = demo::terrain_chunk(
        glam::Vec2::new(0.0, -6.0),
        64,
        0.5,
        1,
        &|x, z| demo::hills_height(x, z, false) + 0.3,
        &demo::hills_weights,
    );
    let start = std::time::Instant::now();
    for _ in 0..20 {
        r.replace_terrain_chunk(ids[4], &data.chunk())
            .expect("replace");
    }
    let ms = start.elapsed().as_secs_f64() * 1000.0 / 20.0;
    eprintln!(
        "replace_terrain_chunk: {ms:.2} ms for {} vertices",
        data.positions.len()
    );
    assert!(ms < 10.0, "{ms} ms");
    capture_any(&mut r);
}

/// Two neighbouring chunks at different levels of detail (every vertex
/// and every fourth): no crack shows the background along their border,
/// and normals from the height function keep the lighting continuous.
#[test]
fn w_terrain_lod_seam() {
    let mut r = renderer(W, H);
    demo::terrain_layers(&mut r);
    let any = r.add_material(&Material::default());
    let height = |x: f32, z: f32| demo::hills_height(x, z, false);
    for (x0, step) in [(-32.0, 1), (0.0, 4)] {
        let data = demo::terrain_chunk(
            glam::Vec2::new(x0, -16.0),
            64,
            0.5,
            step,
            &height,
            &demo::hills_weights,
        );
        let id = r.add_terrain_chunk(&data.chunk()).expect("chunk");
        r.add_item(id, any, &[Mat4::IDENTITY]);
    }
    let aspect = W as f32 / H as f32;
    let cam = demo::camera(Vec3::new(0.0, 9.0, 30.0), Vec3::new(0.0, 0.0, 0.0), aspect);
    setup(&mut r, cam, demo::afternoon_sun(), 14.7);
    let px = capture(&mut r, W, H);
    check("w_terrain_lod_seam", &px);
    // Along the border x = 0, every pixel is terrain (green-brown), not the
    // blue-grey sky below the horizon.
    for k in 0..12 {
        let z = -14.0 + k as f32 * 2.5;
        let p = r
            .project(Vec3::new(0.0, height(0.0, z), z))
            .expect("border in view");
        let c = mean(
            &px,
            p.x as u32 - 1,
            p.y as u32 - 1,
            p.x as u32 + 2,
            p.y as u32 + 2,
        );
        assert!(c[2] < c[1] + 8.0, "border at z {z}: {c:?} looks like sky");
    }
}

/// A beach at the foot of a low bank, seen from just above the sand: the terrain casts with
/// the level it is drawn with, so the coarse level (which spans the bank and lies over the
/// beach) does not shadow the open sand in front of it.
#[test]
fn terrain_casts_no_shadow_on_open_beach() {
    let mut r = renderer(W, H);
    demo::terrain_layers(&mut r);
    let any = r.add_material(&Material::default());
    // Flat beach from z -4.5 seawards, a 1.5 m bank up to z -6, flat land behind it.
    let height = |_: f32, z: f32| 1.5 * ((-4.5 - z) / 1.5).clamp(0.0, 1.0);
    let parts: Vec<_> = [(1, 60.0), (8, f32::INFINITY)]
        .into_iter()
        .map(|(step, reach)| {
            let data = demo::terrain_chunk(
                glam::Vec2::new(-20.0, -30.0),
                40,
                1.0,
                step,
                &height,
                &demo::hills_weights,
            );
            (
                r.add_terrain_chunk(&data.chunk()).expect("chunk"),
                any,
                reach,
            )
        })
        .collect();
    r.add_lod_item(&parts, &[Mat4::IDENTITY]);
    let aspect = W as f32 / H as f32;
    let cam = demo::camera(
        Vec3::new(0.0, 0.5, 12.0),
        Vec3::new(0.0, 0.3, -10.0),
        aspect,
    );
    setup(&mut r, cam, Sun::from_angles(180.0, 50.0), 14.7);
    let px = capture(&mut r, W, H);
    let lum = |z: f32| {
        let p = r.project(Vec3::new(0.0, 0.0, z)).expect("beach in view");
        let c = mean(
            &px,
            p.x as u32 - 2,
            p.y as u32 - 1,
            p.x as u32 + 3,
            p.y as u32 + 2,
        );
        0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2]
    };
    let open = lum(7.0);
    for z in [-3.5, -2.0, 0.0, 1.5] {
        let l = lum(z);
        assert!(
            l > 0.85 * open,
            "beach at z {z}: {l} against {open} in the open: shadowed"
        );
    }
}

/// Rolling terrain with a fine and a coarse level, first seen from far (coarse), then from close
/// by after a jump of the camera, the one frame a film or a sheet of stills takes there: the
/// hand-over between the levels must not leave the ground unshaded. The depth pre-pass used to
/// dither both levels while the terrain's forward pass drew only the nearer one, so wherever the
/// coarse level lies above the fine one the ground stayed black, stippled with the few pixels the
/// dither gave back (on LOW and MEDIUM, and through alpha to coverage on HIGH).
#[test]
fn terrain_lod_hand_over_leaves_no_black_patches() {
    for (name, quality) in [("low", Quality::LOW), ("high", Quality::HIGH)] {
        let mut r = renderer(W, H);
        r.set_quality(quality);
        demo::terrain_layers(&mut r);
        let any = r.add_material(&Material::default());
        let height = |x: f32, z: f32| 1.2 * (x * 0.7).sin() * (z * 0.6).sin();
        let parts: Vec<_> = [(1, 40.0), (8, f32::INFINITY)]
            .into_iter()
            .map(|(step, reach)| {
                let data = demo::terrain_chunk(
                    glam::Vec2::new(-32.0, -44.0),
                    64,
                    1.0,
                    step,
                    &height,
                    &demo::hills_weights,
                );
                (
                    r.add_terrain_chunk(&data.chunk()).expect("chunk"),
                    any,
                    reach,
                )
            })
            .collect();
        r.add_lod_item(&parts, &[Mat4::IDENTITY]);
        let aspect = W as f32 / H as f32;
        let far = demo::camera(
            Vec3::new(0.0, 60.0, 90.0),
            Vec3::new(0.0, 0.0, -10.0),
            aspect,
        );
        setup(&mut r, far, demo::afternoon_sun(), 14.7);
        settle(&mut r);
        let near = demo::camera(
            Vec3::new(0.0, 3.0, 20.0),
            Vec3::new(0.0, 0.0, -10.0),
            aspect,
        );
        r.set_camera(near.0, near.1, near.2);
        let px = capture(&mut r, W, H);
        write_png(
            &out_dir().join(format!("terrain_hand_over_{name}.png")),
            &px,
            W,
            H,
        );
        let mut black = 0;
        for y in H / 2..H {
            for x in W / 4..3 * W / 4 {
                let i = ((y * W + x) * 4) as usize;
                black += (px[i..i + 3].iter().max() < Some(&12)) as usize;
            }
        }
        assert!(
            black == 0,
            "{name}: {black} black ground pixels in the frame after the jump"
        );
    }
}

/// Pixels of two frames that differ by more than 24 levels in a channel.
fn differing(a: &[u8], b: &[u8]) -> usize {
    a.chunks(4)
        .zip(b.chunks(4))
        .filter(|(a, b)| (0..3).any(|c| a[c].abs_diff(b[c]) > 24))
        .count()
}

/// The forest seen from above, then from inside after a jump of the camera: the plants near the
/// eye mid-way through their hand-over from the impostor to their meshes.
fn forest_after_a_jump(quality: Quality) -> Vec<u8> {
    let aspect = W as f32 / H as f32;
    let mut r = renderer(W, H);
    r.set_quality(quality);
    demo::forest(&mut r, 120, 200, 40.0);
    setup(
        &mut r,
        demo::forest_above_camera(aspect),
        demo::afternoon_sun(),
        14.7,
    );
    settle(&mut r);
    let (view, proj, eye) = demo::forest_inside_camera(aspect);
    r.set_camera(view, proj, eye);
    capture(&mut r, W, H)
}

/// The MEDIUM and LOW shaders (`Quality::fast_shading`) take the full shaders' picture of the
/// forest after a jump (`forest_after_a_jump`), with each preset's own shaders and with the full
/// ones. On Intel Iris Xe (Mesa's Vulkan driver) one of the two often shaded blocks of pixels
/// with garbage: white, green and magenta blobs on the impostors (common.wgsl `scratch_floor`).
#[test]
fn fast_shading_matches_full_shading() {
    for (name, preset) in [("low", Quality::LOW), ("medium", Quality::MEDIUM)] {
        let fast = forest_after_a_jump(Quality {
            fast_shading: true,
            ..preset
        });
        let full = forest_after_a_jump(Quality {
            fast_shading: false,
            ..preset
        });
        for (kind, px) in [("fast", &fast), ("full", &full)] {
            write_png(
                &out_dir().join(format!("{kind}_shading_{name}.png")),
                px,
                W,
                H,
            );
        }
        let differing = differing(&fast, &full);
        assert!(
            differing <= 4,
            "{name}: {differing} pixels of the fast shaders' frame differ from the full shaders'"
        );
    }
}

/// One frame of a scene of `shading_is_the_same_every_time`.
fn scene_frame(scene: &str, quality: Quality) -> Vec<u8> {
    let aspect = W as f32 / H as f32;
    if scene == "forest" {
        return forest_after_a_jump(quality);
    }
    let mut r = renderer(W, H);
    r.set_quality(quality);
    if scene == "garden" {
        let lights = demo::garden(&mut r);
        r.set_lights(&lights);
        clear_day(&mut r);
        setup(
            &mut r,
            demo::garden_plan_camera(aspect),
            demo::afternoon_sun(),
            14.7,
        );
        settle(&mut r);
        let (view, proj, eye) = demo::garden_camera(aspect);
        r.set_camera(view, proj, eye);
    } else {
        demo::house(&mut r);
        setup(
            &mut r,
            demo::house_camera(aspect),
            demo::evening_sun(),
            14.0,
        );
        settle(&mut r);
    }
    capture(&mut r, W, H)
}

/// The same scene and frame give the same picture in a new renderer, on every preset: the forest
/// after a jump, the garden's hedges, lawn and house the moment after a jump from the plan (the
/// plants mid-way through their hand-over), and the house's roofs and windows. On Mesa's Intel
/// Vulkan driver two shaders drawing at once overwrote each other's spilled registers (common.wgsl
/// `scratch_floor`): garbage specks in foliage, roofs and glass that differed from frame to frame
/// and from run to run, by hundreds of pixels here.
#[test]
fn shading_is_the_same_every_time() {
    let scenes = ["forest", "garden", "house"];
    for (preset, quality) in Quality::PRESETS {
        for scene in scenes {
            let first = scene_frame(scene, quality);
            let again = scene_frame(scene, quality);
            let differing = differing(&first, &again);
            if differing > 4 {
                for (run, px) in [("first", &first), ("again", &again)] {
                    write_png(
                        &out_dir().join(format!("same_{scene}_{preset}_{run}.png")),
                        px,
                        W,
                        H,
                    );
                }
            }
            assert!(
                differing <= 4,
                "{scene} on {preset}: {differing} pixels differ between two renders of the same frame"
            );
        }
    }
}

/// A pond carved into the terrain: water plane, planar reflection of the
/// trees on the bank, and clay mode.
#[test]
fn x_terrain_pond_and_clay() {
    let mut r = renderer(W, H);
    demo::terrain(&mut r, true);
    let aspect = W as f32 / H as f32;
    let cam = demo::camera(
        Vec3::new(10.0, 2.5, 26.0),
        Vec3::new(18.0, -0.5, 6.0),
        aspect,
    );
    setup(&mut r, cam, demo::afternoon_sun(), 14.7);
    r.set_time(3.0);
    let px = capture(&mut r, W, H);
    check("x_terrain_pond", &px);
    r.set_clay(true);
    let clay = capture(&mut r, W, H);
    check("y_terrain_clay", &clay);
}

/// Pixels that differ from a background render (the plant's silhouette).
fn silhouette(px: &[u8], bg: &[u8]) -> Vec<bool> {
    px.chunks(4)
        .zip(bg.chunks(4))
        .map(|(a, b)| (0..3).any(|c| a[c].abs_diff(b[c]) > 12))
        .collect()
}

/// An impostor next to its source mesh at the hand-over distance, from
/// three azimuths: same silhouette (intersection over union), size (height
/// of the bounding box) and overall brightness, within tolerances.
#[test]
fn z_impostor_matches_its_mesh() {
    let aspect = W as f32 / H as f32;
    let lods = demo::plant_lods(&PlantShape::tree(), 42);
    let build = |impostor: bool| {
        // No ground: shadows would differ (a quad's from a crown's) and are
        // not what is compared here.
        let mut r = renderer(W, H);
        let mats = demo::plant_materials(&mut r, Vec3::new(0.16, 0.3, 0.07), 5);
        let at = [Mat4::from_translation(Vec3::ZERO)];
        if impostor {
            demo::add_plants_with_impostor(&mut r, &lods, &mats, [0.5, 1.0, f32::INFINITY], &at);
        } else {
            demo::add_plants(&mut r, &lods, &mats, [f32::INFINITY; 3], &at);
        }
        r
    };
    let mut mesh = build(false);
    let mut imp = build(true);
    let mut bg = renderer(W, H);
    for (k, azimuth) in [20.0f32, 140.0, 260.0].into_iter().enumerate() {
        let a = azimuth.to_radians();
        let eye = Vec3::new(a.sin() * 22.0, 2.0, a.cos() * 22.0);
        let cam = demo::camera(eye, Vec3::new(0.0, 2.6, 0.0), aspect);
        let shots: Vec<Vec<u8>> = [&mut bg, &mut mesh, &mut imp]
            .into_iter()
            .map(|r| {
                setup(r, cam, demo::afternoon_sun(), 14.7);
                settle(r);
                capture(r, W, H)
            })
            .collect();
        let (sm, si) = (
            silhouette(&shots[1], &shots[0]),
            silhouette(&shots[2], &shots[0]),
        );
        let both = sm.iter().zip(&si).filter(|(a, b)| **a && **b).count();
        let either = sm.iter().zip(&si).filter(|(a, b)| **a || **b).count();
        let iou = both as f32 / either.max(1) as f32;
        let rows = |m: &[bool]| {
            let r: Vec<usize> = (0..H as usize)
                .filter(|y| m[y * W as usize..(y + 1) * W as usize].iter().any(|v| *v))
                .collect();
            (r[r.len() - 1] - r[0]) as f32
        };
        let (hm, hi) = (rows(&sm), rows(&si));
        let bright = |px: &[u8], m: &[bool]| {
            let (mut s, mut n) = (0.0, 0.0);
            for (p, on) in px.chunks(4).zip(m) {
                if *on {
                    s += p[1] as f32;
                    n += 1.0;
                }
            }
            s / n
        };
        let (bm, bi) = (bright(&shots[1], &sm), bright(&shots[2], &si));
        eprintln!("azimuth {azimuth}: IoU {iou:.2}, height {hm} vs {hi}, green {bm:.1} vs {bi:.1}");
        // A crown of 200 cards at ~65 px against a flat atlas: the leaves'
        // exact gaps differ, the outline and size must not.
        assert!(
            iou > 0.55,
            "azimuth {azimuth}: silhouettes overlap {iou:.2}"
        );
        assert!(
            (hi / hm - 1.0).abs() < 0.15,
            "azimuth {azimuth}: height {hm} vs {hi}"
        );
        assert!(
            (bi - bm).abs() < 15.0,
            "azimuth {azimuth}: brightness {bm} vs {bi}"
        );
        if k == 0 {
            let mut pair = shots[1].clone();
            // Left half mesh, right half impostor, for the reference.
            for y in 0..H as usize {
                for x in W as usize / 2..W as usize {
                    let i = (y * W as usize + x) * 4;
                    pair[i..i + 4].copy_from_slice(&shots[2][i..i + 4]);
                }
            }
            check("z_impostor_vs_mesh", &pair);
        }
    }
}

/// A forest of meshes near the camera and impostors beyond, from inside
/// at eye level and from above.
#[test]
fn z_forest() {
    let aspect = W as f32 / H as f32;
    let mut r = renderer(W, H);
    demo::forest(&mut r, 1500, 3000, 60.0);
    r.set_time(1.0);
    setup(
        &mut r,
        demo::forest_inside_camera(aspect),
        demo::afternoon_sun(),
        14.7,
    );
    settle(&mut r);
    check("z_forest_inside", &capture(&mut r, W, H));
    setup(
        &mut r,
        demo::forest_above_camera(aspect),
        demo::afternoon_sun(),
        14.7,
    );
    settle(&mut r);
    let above = capture(&mut r, W, H);
    check("z_forest_above", &above);
    assert!(r.stats().instances > 1000, "{:?}", r.stats());
}

/// An orthographic plan view draws every item at its last level instead of
/// culling it by the view's height (here 220 m, past every cull distance).
#[test]
fn ortho_plan_keeps_the_last_level() {
    let mut r = renderer(160, 90);
    r.set_quality(Quality::MEDIUM);
    demo::forest(&mut r, 300, 600, 60.0);
    let h = 110.0;
    let eye = Vec3::new(0.0, 150.0, 0.0);
    let cam = (
        Mat4::look_at_rh(eye, Vec3::ZERO, Vec3::NEG_Z),
        Mat4::orthographic_rh(-h * 16.0 / 9.0, h * 16.0 / 9.0, -h, h, 0.1, 400.0),
        eye,
    );
    setup(&mut r, cam, demo::afternoon_sun(), 14.7);
    capture_any(&mut r);
    assert!(r.stats().instances >= 900, "{:?}", r.stats());
}

/// Instances crossing the cull distance dissolve over a few frames with a
/// cull fade (still drawn the frame after the camera backs off, gone once
/// the dissolve ran), and vanish at once without one.
#[test]
fn cull_fade_dissolves_over_a_few_frames() {
    let counts = |band: f32| {
        let mut r = renderer(160, 90);
        let lods = demo::plant_lods(&PlantShape::shrub(), 9);
        let mats = demo::plant_materials(&mut r, Vec3::new(0.14, 0.26, 0.06), 3);
        let tufts: Vec<Mat4> = (0..40)
            .map(|i| Mat4::from_translation(Vec3::new(0.0, 0.0, -10.0 - i as f32)))
            .collect();
        // One mesh level up to the cull distance: a switch between two mesh levels dissolves
        // whatever the cull fade (lib.rs `update_lods`), so only the cut is measured here.
        let item = demo::add_plants(&mut r, &lods, &mats, [30.0, 30.0, 30.0], &tufts);
        r.set_item_cull_fade(item, band);
        let at = |z: f32| {
            demo::camera(
                Vec3::new(0.0, 1.7, z),
                Vec3::new(0.0, 0.0, z - 30.0),
                16.0 / 9.0,
            )
        };
        setup(&mut r, at(0.0), demo::afternoon_sun(), 14.7);
        settle(&mut r);
        let (view, proj, eye) = at(12.0);
        r.set_camera(view, proj, eye);
        capture_any(&mut r);
        let first = r.stats().instances;
        for _ in 0..20 {
            capture_any(&mut r);
        }
        (first, r.stats().instances)
    };
    let (cut, cut_later) = counts(0.0);
    assert_eq!(cut, cut_later, "without a fade the cut is immediate");
    let (fading, settled) = counts(10.0);
    assert!(fading > settled, "dissolving {fading}, settled {settled}");
    assert_eq!(settled, cut_later, "the dissolve ends where the cut is");
}

/// Clay is neutral everywhere, foliage and impostors included: no pixel
/// below the horizon keeps a green cast (the ground's bounce light used to
/// carry the lawn colour into leaves facing down).
#[test]
fn z_forest_clay() {
    let aspect = W as f32 / H as f32;
    let mut r = renderer(W, H);
    demo::forest(&mut r, 300, 600, 60.0);
    r.set_clay(true);
    let eye = Vec3::new(0.0, 2.0, 40.0);
    setup(
        &mut r,
        demo::camera(eye, Vec3::new(0.0, 2.5, 0.0), aspect),
        demo::afternoon_sun(),
        14.7,
    );
    settle(&mut r);
    let px = capture(&mut r, W, H);
    let greenest = px
        .chunks(4)
        .map(|p| p[1] as f32 - 0.5 * (p[0] as f32 + p[2] as f32))
        .fold(f32::MIN, f32::max);
    assert!(
        greenest < 8.0,
        "a pixel is {greenest} levels greener than grey"
    );
    check("z_forest_clay", &px);
}

/// The renderer's own counters: draws and triangles of a frame, visible
/// lights, memory, render size.
#[test]
fn stats_count_the_frame() {
    let mut r = renderer(320, 180);
    r.set_quality(Quality::MEDIUM);
    let lights = demo::garden(&mut r);
    r.set_lights(&lights);
    setup(
        &mut r,
        demo::garden_camera(16.0 / 9.0),
        demo::dusk_sun(),
        7.0,
    );
    capture_any(&mut r);
    let s = r.stats();
    assert!(s.draw_calls > 10 && s.triangles > 10_000, "{s:?}");
    assert!(s.instances > 10 && s.visible_lights >= 3, "{s:?}");
    assert!(s.texture_bytes > 1 << 20, "{s:?}");
    assert_eq!(s.render_size, (240, 135), "MEDIUM renders at 0.75");
}

/// 1920x1080 beauty shots of scene (b), high and medium quality:
/// `cargo test -p visioncraft-render -- --ignored beauty`.
#[test]
#[ignore]
fn beauty_house_evening() {
    let (w, h) = (1920, 1080);
    for (name, quality) in [("high", Quality::HIGH), ("medium", Quality::MEDIUM)] {
        let mut r = renderer(w, h);
        r.set_quality(quality);
        demo::house(&mut r);
        setup(
            &mut r,
            demo::house_camera(w as f32 / h as f32),
            demo::evening_sun(),
            14.0,
        );
        let px = capture(&mut r, w, h);
        let path = out_dir().join(format!("beauty_house_evening_{name}.png"));
        write_png(&path, &px, w, h);
        eprintln!("wrote {}", path.display());
    }
}

/// A renderer keeps nothing of one picture's sky in the next: a dusk frame after a noon one
/// (another sun, exposure, haze and sun glow) matches a dusk frame from a fresh renderer.
#[test]
fn p_dusk_after_noon_matches_a_fresh_dusk() {
    let aspect = W as f32 / H as f32;
    let frame = |r: &mut Renderer, sun: Sun, ev: f32, haze: f32, glow: f32, cover: f32| {
        setup(r, demo::house_camera(aspect), sun, ev);
        r.set_atmosphere(&Atmosphere {
            haze,
            sun_glow: glow,
            ..Default::default()
        });
        r.set_clouds(&visioncraft_render::Clouds {
            cover,
            ..Default::default()
        });
        r.finish_environment();
        capture(r, W, H)
    };
    let fresh = || {
        let mut r = renderer(W, H);
        demo::house(&mut r);
        r.set_sky(&Sky::Physical).unwrap();
        r
    };
    let dusk = Sun::from_angles(300.0, -1.0);
    let mut diffs = Vec::new();
    for (haze, glow, cover) in [
        (0.8, 0.36, 0.3),
        (0.8, 0.36, 0.0),
        (1.0, 0.5, 0.0),
        (1.0, 0.5, 0.3),
    ] {
        let want = frame(&mut fresh(), dusk, 8.0, 0.8, 0.36, cover);
        let mut used = fresh();
        frame(&mut used, demo::afternoon_sun(), 15.0, haze, glow, cover);
        let got = frame(&mut used, dusk, 8.0, 0.8, 0.36, cover);
        let diff = want
            .iter()
            .zip(&got)
            .map(|(a, b)| f64::from(a.abs_diff(*b)))
            .sum::<f64>()
            / want.len() as f64;
        diffs.push(((haze, glow, cover), diff));
    }
    assert!(diffs.iter().all(|d| d.1 < 1.0), "{diffs:?}");
}

/// The endless ground is drawn in two parts when there is a sky volume, the cells near it with
/// the volume's lookup and the others without (lib.rs `ground_pipeline`): together they cover
/// the ground exactly once, and the near part does take the volume.
#[test]
fn endless_ground_takes_the_sky_volume_near_it() {
    let mut r = renderer(W, H);
    r.set_ground(Some(visioncraft_render::Ground {
        color: [0.3, 0.3, 0.3],
        variation: 0.0,
        ..Default::default()
    }));
    let aspect = W as f32 / H as f32;
    let cam = demo::camera(Vec3::new(-6.0, 9.0, 14.0), Vec3::ZERO, aspect);
    setup(&mut r, cam, Sun::from_angles(160.0, 60.0), 14.0);
    let none = capture(&mut r, W, H);
    let dims = [8u32, 4, 8];
    let n = (dims[0] * dims[1] * dims[2]) as usize;
    let volume = |sky: f32, r: &mut Renderer| {
        let samples = vec![[sky, 0.0, 0.0, 0.0]; n];
        let room = vec![[0.0, 0.0, 0.0, sky]; n];
        let solid = vec![0u8; 40 * 20 * 40];
        r.set_sky_volume(Some((
            [-4.0, -1.0, -4.0],
            1.0,
            dims,
            &samples,
            &room,
            (&solid, [40, 20, 40]),
        )));
        settle(r);
        capture(r, W, H)
    };
    // A volume open to the whole sky changes nothing: no cell is drawn twice or left out.
    let open = volume(1.0, &mut r);
    let differ = none
        .chunks(4)
        .zip(open.chunks(4))
        .filter(|(a, b)| a.iter().zip(b.iter()).any(|(x, y)| x.abs_diff(*y) > 2))
        .count();
    assert!(
        differ <= 4,
        "{differ} pixels differ with an open-sky volume"
    );
    // A closed one darkens the ground inside it and nothing far from it.
    let closed = volume(0.0, &mut r);
    let at = |px: &[u8], p: Vec3| {
        let q = r.project(p).expect("in view");
        scene_luminance(mean(
            px,
            q.x as u32 - 3,
            q.y as u32 - 3,
            q.x as u32 + 4,
            q.y as u32 + 4,
        ))
    };
    let (inside, far) = (Vec3::ZERO, Vec3::new(14.0, 0.0, -6.0));
    assert!(
        at(&closed, inside) < 0.95 * at(&none, inside),
        "the ground in a closed volume is not darker: {} vs {}",
        at(&closed, inside),
        at(&none, inside)
    );
    assert!(
        (at(&closed, far) - at(&none, far)).abs() < 0.02 * at(&none, far) + 0.5,
        "the ground far from the volume changed: {} vs {}",
        at(&closed, far),
        at(&none, far)
    );
}

/// A plan underlay lies flat and unlit on the ground, the right way up (image top-left at the
/// first corner, north up in the plan view), in its own colours and at its opacity.
#[test]
fn underlay_shows_in_its_own_colours_the_right_way_up() {
    use visioncraft_render::{ColorSpace, TextureDesc, UnderlayQuad};
    let mut r = renderer(W, H);
    // 2 x 2 pixels: top-left red, top-right green, bottom-left blue, bottom-right white.
    let rgba8: [u8; 16] = [
        255, 0, 0, 255, 0, 255, 0, 255, //
        0, 0, 255, 255, 255, 255, 255, 255,
    ];
    let texture = r
        .add_texture(&TextureDesc {
            width: 2,
            height: 2,
            rgba8: &rgba8,
            color_space: ColorSpace::Srgb,
            repeat: false,
        })
        .unwrap();
    let corners = [
        [0.0, 0.02, 0.0],
        [8.0, 0.02, 0.0],
        [8.0, 0.02, 8.0],
        [0.0, 0.02, 8.0],
    ];
    setup(
        &mut r,
        demo::garden_plan_camera(W as f32 / H as f32),
        demo::afternoon_sun(),
        14.7,
    );
    let sample = |r: &Renderer, px: &[u8], p: Vec3| {
        let q = r.project(p).expect("in view");
        mean(
            px,
            q.x as u32 - 1,
            q.y as u32 - 1,
            q.x as u32 + 2,
            q.y as u32 + 2,
        )
    };
    // Nothing drawn: the sample points are the empty background.
    let empty = capture(&mut r, W, H);
    let bare = sample(&r, &empty, Vec3::new(2.0, 0.0, 2.0));

    r.set_underlays(&[UnderlayQuad {
        texture,
        corners,
        opacity: 1.0,
    }]);
    let px = capture(&mut r, W, H);
    let (red, green, blue, white) = (
        sample(&r, &px, Vec3::new(2.0, 0.0, 2.0)),
        sample(&r, &px, Vec3::new(6.0, 0.0, 2.0)),
        sample(&r, &px, Vec3::new(2.0, 0.0, 6.0)),
        sample(&r, &px, Vec3::new(6.0, 0.0, 6.0)),
    );
    // Each quarter is its image colour (bilinear filtering bleeds a little at the neighbours).
    let all = format!("{red:?} {green:?} {blue:?} {white:?}");
    assert!(red[0] > 220.0 && red[1] < 60.0 && red[2] < 60.0, "{all}");
    assert!(
        green[1] > 220.0 && green[0] < 60.0 && green[2] < 60.0,
        "{all}"
    );
    assert!(blue[2] > 220.0 && blue[0] < 60.0 && blue[1] < 60.0, "{all}");
    assert!(white.iter().all(|c| *c > 220.0), "{all}");
    // outside the quad nothing changed
    let outside = sample(&r, &px, Vec3::new(-6.0, 0.0, 2.0));
    let outside_before = sample(&r, &empty, Vec3::new(-6.0, 0.0, 2.0));
    assert_eq!(outside, outside_before);

    // half see-through: between the plan's red and what lies under it
    r.set_underlays(&[UnderlayQuad {
        texture,
        corners,
        opacity: 0.5,
    }]);
    let px = capture(&mut r, W, H);
    let half = sample(&r, &px, Vec3::new(2.0, 0.0, 2.0));
    assert!(
        half[0] > bare[0].min(255.0) * 0.5 && half[1] < 200.0 && half != red && half != bare,
        "half {half:?}, bare {bare:?}"
    );

    r.set_underlays(&[]);
    let px = capture(&mut r, W, H);
    assert_eq!(sample(&r, &px, Vec3::new(2.0, 0.0, 2.0)), bare);
}

/// Volumetric clouds: drawn over the sky where asked for (some cloud, some sky, nothing
/// non-finite), a storm darker than fair weather, and at a quality without them (LOW) exactly
/// the flat layer, so the cheapest preset keeps its look and cost.
#[test]
fn volumetric_clouds_fall_back_to_the_flat_layer() {
    let aspect = W as f32 / H as f32;
    let up = demo::camera(Vec3::new(0.0, 1.5, 6.0), Vec3::new(0.0, 8.0, -20.0), aspect);
    let frame = |quality: Quality, clouds: visioncraft_render::Clouds| {
        let mut r = renderer(W, H);
        r.set_quality(quality);
        demo::spheres(&mut r);
        setup(&mut r, up, demo::noon_sun(), 15.0);
        r.set_sky(&Sky::Physical).unwrap();
        r.set_clouds(&clouds);
        r.finish_environment();
        settle(&mut r);
        capture(&mut r, W, H)
    };
    let fair = visioncraft_render::Clouds {
        cover: 0.5,
        volumetric: true,
        ..Default::default()
    };
    let flat = visioncraft_render::Clouds {
        volumetric: false,
        ..fair
    };
    assert_eq!(frame(Quality::LOW, fair), frame(Quality::LOW, flat));
    let lit = frame(Quality::HIGH, fair);
    let sky = |px: &[u8]| {
        let rows = (0..H / 3).flat_map(|y| (0..W).map(move |x| (x, y)));
        let lum: Vec<f32> = rows
            .map(|(x, y)| {
                let i = ((y * W + x) * 4) as usize;
                (px[i] as f32 + px[i + 1] as f32 + px[i + 2] as f32) / 3.0
            })
            .collect();
        let mean = lum.iter().sum::<f32>() / lum.len() as f32;
        let spread = lum.iter().map(|l| (l - mean).abs()).sum::<f32>() / lum.len() as f32;
        (mean, spread)
    };
    let (fair_mean, fair_spread) = sky(&lit);
    assert!(
        fair_spread > 4.0,
        "clouds and sky in the fair sky: {fair_spread}"
    );
    let storm = frame(
        Quality::HIGH,
        visioncraft_render::Clouds {
            cover: 1.0,
            overcast: 1.0,
            storm: 1.0,
            ..fair
        },
    );
    write_png(&out_dir().join("clouds_fair.png"), &lit, W, H);
    write_png(&out_dir().join("clouds_storm.png"), &storm, W, H);
    let (storm_mean, _) = sky(&storm);
    assert!(
        storm_mean < fair_mean,
        "a storm sky is darker: {storm_mean} vs {fair_mean}"
    );
}

/// Lightning in a storm (`Clouds::lightning`): at a moment with a flash the picture is lighter
/// than between flashes, and the same moment of the animation clock gives the same picture, so
/// a film shows the same flashes every time.
#[test]
fn lightning_flashes_at_fixed_moments() {
    let aspect = W as f32 / H as f32;
    let view = demo::camera(Vec3::new(0.0, 1.5, 6.0), Vec3::new(0.0, 4.0, -20.0), aspect);
    let frame = |t: f64| {
        let mut r = renderer(W, H);
        r.set_quality(Quality::HIGH);
        demo::spheres(&mut r);
        setup(&mut r, view, demo::noon_sun(), 12.0);
        r.set_sky(&Sky::Physical).unwrap();
        r.set_clouds(&visioncraft_render::Clouds {
            cover: 1.0,
            overcast: 1.0,
            storm: 1.0,
            volumetric: true,
            lightning: 0.5,
            ..Default::default()
        });
        r.set_time(t);
        r.finish_environment();
        settle(&mut r);
        capture(&mut r, W, H)
    };
    let mean = |px: &[u8]| {
        px.chunks(4)
            .map(|p| (p[0] as f32 + p[1] as f32 + p[2] as f32) / 3.0)
            .sum::<f32>()
            / (px.len() / 4) as f32
    };
    // At 0.5 the first minute's first flash comes at 15.3 s; one strikes at 151.74 s.
    let between = frame(1.0);
    let flash = frame(151.74);
    write_png(&out_dir().join("lightning_between.png"), &between, W, H);
    write_png(&out_dir().join("lightning_flash.png"), &flash, W, H);
    assert!(
        mean(&flash) > mean(&between) + 8.0,
        "a flash lights the storm: {} vs {}",
        mean(&flash),
        mean(&between)
    );
    assert!(frame(151.74) == flash, "the same moment, the same flash");
}

/// The volumetric clouds' cost a frame once their image is settled, per preset at 1280x720
/// (prints it; `cargo test -p visioncraft-render --test reference -- --ignored cloud_cost
/// --nocapture`).
#[test]
#[ignore]
fn cloud_cost() {
    let (w, h) = (1280, 720);
    let up = demo::camera(
        Vec3::new(0.0, 1.5, 6.0),
        Vec3::new(0.0, 6.0, -20.0),
        w as f32 / h as f32,
    );
    for (name, quality) in Quality::PRESETS {
        let mut r = renderer(w, h);
        r.set_quality(quality);
        demo::spheres(&mut r);
        setup(&mut r, up, demo::noon_sun(), 15.0);
        r.set_sky(&Sky::Physical).unwrap();
        r.set_clouds(&visioncraft_render::Clouds {
            cover: 0.6,
            volumetric: true,
            ..Default::default()
        });
        let mut ms = Vec::new();
        for _ in 0..24 {
            capture_any(&mut r);
            let stats = r.stats();
            if let Some(t) = stats.gpu_passes.iter().find(|p| p.0 == "clouds") {
                ms.push(t.1);
            }
        }
        ms.sort_by(f32::total_cmp);
        let median = ms.get(ms.len() / 2).copied().unwrap_or(0.0);
        eprintln!("{name}: clouds {median:.2} ms a frame ({} timed)", ms.len());
    }
}

/// GPU grass (`set_grass`) over the grey ground of the house scene: green blades in the lower
/// half of the picture at HIGH, none at LOW (where the app draws its tufts), and the mask
/// removed again leaves the picture as it was.
#[test]
fn grass_grows_on_its_mask_and_not_at_low() {
    let mut r = renderer(W, H);
    demo::house(&mut r);
    setup(
        &mut r,
        demo::camera(
            Vec3::new(3.0, 0.6, 12.0),
            Vec3::new(0.0, 0.0, 6.0),
            W as f32 / H as f32,
        ),
        demo::noon_sun(),
        14.0,
    );
    // Green, minus red and blue, summed over the lower half of the picture.
    let green = |px: &[u8]| -> i64 {
        px[(W * H * 2) as usize..]
            .chunks(4)
            .map(|p| 2 * i64::from(p[1]) - i64::from(p[0]) - i64::from(p[2]))
            .sum()
    };
    let bare = capture(&mut r, W, H);
    let (side, cell) = (200u32, 0.08f32);
    let n = (side * side) as usize;
    // A lawn 16 m square in front of the house, 5 cm high, no flowers.
    let params = vec![[255u8, ((0.05f32 / 1.2).sqrt() * 255.0) as u8, 0, 0]; n];
    let heights = vec![0.0f32; n];
    let kinds = [visioncraft_render::GrassKind {
        color: [0.1, 0.18, 0.04],
        stripes_m: 0.0,
        stripes_dir: [1.0, 0.0],
        dry: 0.0,
    }];
    let field = visioncraft_render::GrassField {
        origin: [-8.0, 4.0],
        cell_m: cell,
        size: [side, side],
        params: &params,
        heights: &heights,
        kinds: &kinds,
        flowers: [[1.0; 3]; 4],
    };
    r.set_grass(Some(&field));
    let grown = capture(&mut r, W, H);
    assert!(
        green(&grown) > green(&bare) + i64::from(W * H) * 4,
        "{} vs {}",
        green(&grown),
        green(&bare)
    );
    r.set_quality(Quality::LOW);
    let low_bare = {
        r.set_grass(None);
        capture(&mut r, W, H)
    };
    r.set_grass(Some(&field));
    assert_eq!(capture(&mut r, W, H), low_bare, "LOW draws no GPU grass");
    r.set_quality(Quality::HIGH);
    r.set_grass(None);
    let again = capture(&mut r, W, H);
    let differ = again
        .chunks(4)
        .zip(bare.chunks(4))
        .filter(|(a, b)| a.iter().zip(*b).any(|(x, y)| x.abs_diff(*y) > TOLERANCE))
        .count();
    assert!(differ <= MAX_DIFFERING, "{differ} pixels differ");
}

fn saturation(c: [f32; 3]) -> f32 {
    let max = c[0].max(c[1]).max(c[2]);
    (max - c[0].min(c[1]).min(c[2])) / max
}

/// A higher turbidity gives the physical sky a paler zenith; the default is the sky as drawn.
#[test]
fn turbidity_pales_the_physical_sky() {
    let aspect = W as f32 / H as f32;
    let mut r = renderer(W, H);
    demo::spheres(&mut r);
    let up = demo::camera(Vec3::new(0.0, 1.5, 6.0), Vec3::new(0.0, 6.0, 0.0), aspect);
    setup(&mut r, up, demo::noon_sun(), 15.0);
    let clear = mean(&capture(&mut r, W, H), 0, 0, W, 20);
    r.set_turbidity(8.0);
    settle(&mut r);
    let dusty = mean(&capture(&mut r, W, H), 0, 0, W, 20);
    assert!(
        saturation(dusty) < saturation(clear),
        "zenith: clear {clear:?}, dusty {dusty:?}"
    );
    r.set_turbidity(visioncraft_render::sky::TURBIDITY);
    settle(&mut r);
    let back = mean(&capture(&mut r, W, H), 0, 0, W, 20);
    for c in 0..3 {
        assert!(
            (back[c] - clear[c]).abs() < 1.0,
            "default restores: {back:?} vs {clear:?}"
        );
    }
}

/// The underside of a slab is lit by the light the ground bounces: a warm bounce albedo makes
/// it warmer than the default grey.
#[test]
fn warm_bounce_albedo_warms_the_underside() {
    let aspect = W as f32 / H as f32;
    let mut r = renderer(W, H);
    let mut slab = MeshData::default();
    slab.add_box(Vec3::new(-30.0, 3.0, -30.0), Vec3::new(30.0, 3.2, 30.0));
    let slab = r.add_mesh(&slab.mesh()).expect("slab");
    let white = r.add_material(&Material {
        base_color: [0.8, 0.8, 0.8, 1.0],
        roughness: 0.9,
        ..Default::default()
    });
    r.add_item(slab, white, &[Mat4::IDENTITY]);
    let up = demo::camera(Vec3::new(0.0, 1.0, 0.0), Vec3::new(0.0, 3.0, -4.0), aspect);
    setup(&mut r, up, demo::noon_sun(), 12.0);
    settle(&mut r);
    let grey = mean(&capture(&mut r, W, H), W / 4, H / 4, 3 * W / 4, 3 * H / 4);
    r.set_bounce_albedo(Some([0.6, 0.45, 0.3]));
    settle(&mut r);
    let warm = mean(&capture(&mut r, W, H), W / 4, H / 4, 3 * W / 4, 3 * H / 4);
    assert!(
        warm[0] / warm[2] > grey[0] / grey[2] + 0.02,
        "underside: grey bounce {grey:?}, warm bounce {warm:?}"
    );
}
