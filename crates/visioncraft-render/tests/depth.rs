//! Depth precision on the GPU: a box inside a wall does not show through the wall's face,
//! from hundreds of metres and from kilometres, with a near plane of 1 cm and an infinite far
//! plane (`perspective` without a far plane), which the camera's reversed depth buffer makes
//! possible. No reference images: each picture with the box is compared with the same scene
//! without it. No adapter means failure (the device `expect`s), never a silent skip; the
//! pictures are of simple geometry, so a software rasteriser gives the same answers.

use std::path::PathBuf;
use std::sync::OnceLock;

use glam::{Mat4, Vec3};
use visioncraft_render::demo::{self, Camera, MeshData};
use visioncraft_render::{
    Atmosphere, Ground, ItemId, Material, Quality, Renderer, Sun, depth_resolution,
    headless_device, perspective,
};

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

/// Writes a picture to target/tmp/depth/<name>.png, to look at one.
fn save(name: &str, pixels: &[u8], w: u32, h: u32) {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("depth");
    std::fs::create_dir_all(&dir).expect("mkdir");
    let file = std::fs::File::create(dir.join(format!("{name}.png"))).expect("png file");
    let mut enc = png::Encoder::new(file, w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header()
        .expect("png header")
        .write_image_data(pixels)
        .expect("png data");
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

/// Lets the renderer's own state settle (its sky LUTs, shadow maps and history) first.
fn settle(r: &mut Renderer) {
    for _ in 0..3 {
        capture_any(r);
    }
}

/// A plain scene: the endless ground, a high sun in front of the wall (azimuth 20 degrees, 60
/// up, so the wall's face and the box's are lit: in the shade of a sun behind the wall the two
/// differed by less than 8 in a channel nearly everywhere, and the control counted one pixel),
/// no haze (the default 2.5 per km washed a box 1.5 km away to within 8 of the facade behind
/// it), no clouds, no rain, no aerial perspective.
fn scene(w: u32, h: u32, quality: Quality, (view, proj, eye): Camera) -> Renderer {
    let mut r = renderer(w, h);
    r.set_quality(quality);
    r.set_ground(Some(Ground::default()));
    r.set_atmosphere(&Atmosphere {
        haze: 0.0,
        ..Default::default()
    });
    r.set_sun(&Sun::from_angles(20.0, 60.0));
    r.set_exposure(15.0);
    r.set_aerial_perspective(false);
    r.set_camera(view, proj, eye);
    r
}

fn material(rgb: [f32; 3]) -> Material {
    Material {
        base_color: [rgb[0], rgb[1], rgb[2], 1.0],
        roughness: 0.9,
        ..Default::default()
    }
}

/// A grey wall `wall` (x, y, z) standing on the ground at the origin, spanning z from -wall.z
/// to 0 with its face towards -Z, at `wall.z`.
fn add_wall(r: &mut Renderer, wall: Vec3) {
    let mut m = MeshData::default();
    m.add_box(
        Vec3::new(-wall.x / 2.0, 0.0, -wall.z),
        Vec3::new(wall.x / 2.0, wall.y, 0.0),
    );
    let mesh = r.add_mesh(&m.mesh()).expect("wall mesh");
    let grey = r.add_material(&material([0.8, 0.8, 0.8]));
    r.add_item(mesh, grey, &[Mat4::IDENTITY]);
}

/// A magenta box between `min` and `max`. Double-sided on purpose: that gives it a pipeline of
/// its own, so the depth pre-pass issues it as a call of its own. In one indirect multi-draw
/// with the wall (lavapipe, Mesa 26.1) the later sub-draw covered the earlier one whatever the
/// depth: a box 5 m behind the wall was drawn over it. `a_box_in_one_batch_with_the_wall...`
/// keeps that case for a GPU.
fn box_item(r: &mut Renderer, min: Vec3, max: Vec3) -> ItemId {
    let mut m = MeshData::default();
    m.add_box(min, max);
    let mesh = r.add_mesh(&m.mesh()).expect("box mesh");
    let magenta = r.add_material(&Material {
        base_color: [1.0, 0.0, 1.0, 1.0],
        roughness: 0.9,
        double_sided: true,
        ..Default::default()
    });
    r.add_item(mesh, magenta, &[Mat4::IDENTITY])
}

/// A magenta box `inside` centred on x = 0 and on `centre_y`, whose face towards the camera
/// (towards -Z) is `gap` metres behind the wall's face (in front of it when negative). The
/// tests stand it on the ground (`centre_y` = half its height), inside the wall: the endless
/// ground is a backdrop and hides nothing below it.
fn add_box(r: &mut Renderer, wall: Vec3, inside: Vec3, centre_y: f32, gap: f32) -> ItemId {
    box_item(
        r,
        Vec3::new(-inside.x / 2.0, centre_y - inside.y / 2.0, -wall.z + gap),
        Vec3::new(
            inside.x / 2.0,
            centre_y + inside.y / 2.0,
            -wall.z + gap + inside.z,
        ),
    )
}

/// The pixels of `p` that differ from the same picture without the box (`without`), in any
/// colour channel by more than 8: where the box shows.
fn box_pixels(p: &[u8], without: &[u8]) -> usize {
    p.as_chunks::<4>()
        .0
        .iter()
        .zip(without.as_chunks::<4>().0.iter())
        .filter(|(a, b)| (0..3).any(|k| a[k].abs_diff(b[k]) > 8))
        .count()
}

/// The camera looking from `eye` along `dir`, with `proj`.
fn looking(eye: Vec3, dir: Vec3, proj: Mat4) -> Camera {
    (Mat4::look_at_rh(eye, eye + dir, Vec3::Y), proj, eye)
}

/// For each gap, one after another: the box in the scene, one frame, and the pixels where it
/// shows against the picture without it. The first gap is negative (the box in front of the
/// wall) and must be seen; every other gap must leave the picture as it was without the box.
/// Prints the counts and the depth buffer's resolution at the box's face. `view_distance` is
/// `set_view_distance`'s scale (1: the default).
fn hidden_behind(
    name: &str,
    (w, h): (u32, u32),
    quality: Quality,
    camera: Camera,
    view_distance: f32,
    (wall, inside, centre_y): (Vec3, Vec3, f32),
    gaps: &[f32],
) -> Vec<usize> {
    let mut r = scene(w, h, quality, camera);
    r.set_view_distance(view_distance);
    add_wall(&mut r, wall);
    settle(&mut r);
    let without = capture(&mut r, w, h);
    let preset = Quality::PRESETS
        .iter()
        .find(|(_, q)| *q == quality)
        .map_or("custom", |(name, _)| *name);
    let file = format!("{}-{preset}-{w}x{h}", name.replace(' ', "-"));
    save(&format!("{file}-without"), &without, w, h);
    let (view, proj, _) = camera;
    let mut counts = Vec::new();
    for &gap in gaps {
        let item = add_box(&mut r, wall, inside, centre_y, gap);
        let p = capture(&mut r, w, h);
        let n = box_pixels(&p, &without);
        save(&format!("{file}-gap{gap:+.3}"), &p, w, h);
        // The box's face towards the camera, and its depth along the view axis.
        let face = Vec3::new(0.0, centre_y, -wall.z + gap);
        let d = -(view * face.extend(1.0)).z;
        println!(
            "{name}, {preset}, {w}x{h}: gap {gap:+.3} m at {d:.1} m (a reversed buffer resolves \
             {:.3e} m there): {n} pixels of the box show",
            depth_resolution(proj, d)
        );
        r.remove_item(item);
        counts.push(n);
    }
    counts
}

#[test]
fn a_box_12_cm_inside_a_wall_stays_hidden_from_400_m_with_a_1_cm_near_plane() {
    let (wall, inside) = (Vec3::new(30.0, 12.0, 1.0), Vec3::new(8.0, 8.0, 0.5));
    let gaps = [-0.5, 0.12];
    for quality in [Quality::HIGH, Quality::LOW] {
        let mut size = (1280, 720);
        let counts = loop {
            let aspect = size.0 as f32 / size.1 as f32;
            let camera = looking(
                Vec3::new(-50.0, 1.7, -400.5),
                Vec3::new(50.0, 0.0, 400.0),
                perspective(50f32.to_radians(), aspect, 0.01, None),
            );
            let counts = hidden_behind(
                "wall at 400 m",
                size,
                quality,
                camera,
                1.0,
                (wall, inside, inside.y / 2.0),
                &gaps,
            );
            // A bigger picture when the control covers too few pixels to count on.
            if counts[0] >= 50 || size == (1920, 1080) {
                break counts;
            }
            size = (1920, 1080);
        };
        let (seen, leaks) = (counts[0], &counts[1..]);
        assert!(
            seen >= 50,
            "{quality:?}: the box in front of the wall shows in {seen} pixels"
        );
        assert!(
            leaks.iter().all(|&n| n == 0),
            "{quality:?}: the box inside the wall shows through in {leaks:?} pixels"
        );
    }
}

#[test]
fn a_room_7_m_behind_a_facade_stays_hidden_from_2_km_with_a_1_cm_near_plane() {
    let (wall, inside) = (Vec3::new(600.0, 240.0, 40.0), Vec3::new(300.0, 160.0, 10.0));
    let gaps = [-500.0, 7.2];
    let size = (1280, 720);
    let aspect = size.0 as f32 / size.1 as f32;
    let camera = looking(
        Vec3::new(-1154.0, 1.7, -20.0 - 2000.0),
        Vec3::new(1154.0, 0.0, 2000.0),
        perspective(50f32.to_radians(), aspect, 0.01, None),
    );
    let (wall, inside, centre_y) = (wall, inside, inside.y / 2.0);
    let shape = (wall, inside, centre_y);
    let counts = hidden_behind(
        "facade at 2 km",
        size,
        Quality::HIGH,
        camera,
        1.0,
        shape,
        &gaps,
    );
    // From 2 km the LOD distances may end before the facade: then further out.
    let counts = if counts[0] >= 50 {
        counts
    } else {
        println!(
            "facade at 2 km: the control shows in {} pixels at the default view distance; \n             raising it to 20",
            counts[0]
        );
        hidden_behind(
            "facade at 2 km, view distance 20",
            size,
            Quality::HIGH,
            camera,
            20.0,
            shape,
            &gaps,
        )
    };
    let (seen, leaks) = (counts[0], &counts[1..]);
    assert!(
        seen >= 50,
        "the box in front of the facade shows in {seen} pixels"
    );
    assert!(
        leaks.iter().all(|&n| n == 0),
        "the room behind the facade shows through in {leaks:?} pixels"
    );
}

/// Mean RGB of a pixel rectangle.
fn mean(pixels: &[u8], w: u32, (x0, y0, x1, y1): (u32, u32, u32, u32)) -> [f32; 3] {
    let mut sum = [0.0; 3];
    for y in y0..y1 {
        for x in x0..x1 {
            let i = ((y * w + x) * 4) as usize;
            for c in 0..3 {
                sum[c] += pixels[i + c] as f32;
            }
        }
    }
    sum.map(|s| s / ((x1 - x0) * (y1 - y0)) as f32)
}

#[test]
fn what_is_2_cm_from_the_eye_is_drawn_with_a_1_cm_near_plane() {
    let (w, h) = (320, 180);
    let aspect = w as f32 / h as f32;
    let eye = Vec3::new(0.0, 1.7, 0.0);
    let camera = looking(
        eye,
        Vec3::NEG_Z,
        perspective(50f32.to_radians(), aspect, 0.01, None),
    );
    let size = Vec3::new(0.04, 0.04, 0.01);
    // A box from 1.5 to 2.5 cm from the eye covers the centre pixel; one from 0.2 to 0.6 cm is
    // in front of the near plane and is clipped away.
    for (near_face, far_face, drawn) in [(0.025, 0.015, true), (0.006, 0.002, false)] {
        let mut r = scene(w, h, Quality::HIGH, camera);
        box_item(
            &mut r,
            Vec3::new(-size.x / 2.0, eye.y - size.y / 2.0, -near_face),
            Vec3::new(size.x / 2.0, eye.y + size.y / 2.0, -far_face),
        );
        settle(&mut r);
        let p = capture(&mut r, w, h);
        let i = ((h / 2 * w + w / 2) * 4) as usize;
        let (red, green, blue) = (p[i], p[i + 1], p[i + 2]);
        // Magenta, tone mapped: red and blue well over green (the sky behind it is bluer than red).
        let magenta = red > 80 && blue > 80 && red > green + 40 && blue > green + 40;
        println!("box {near_face:.3}-{far_face:.3} m: centre pixel {red} {green} {blue}");
        assert_eq!(magenta, drawn, "centre pixel {red} {green} {blue}");
    }
}

/// The direction through a pixel comes from the projection, not from a point reconstructed
/// near the eye: with the eye kilometres from the origin a 1 cm near plane must not move the
/// sky (the reconstructed point sat 2 x near from the eye, where an f32 world position had
/// lost the direction). The sun's glare is on: its small, bright lobe follows the pixel ray
/// (shafts.wgsl), where the sky's own gradient alone moved 56 to 546 pixels between runs.
/// No ambient occlusion and no contact shadows: they rebuild normals from differences of the
/// linear depth, and on the far ground 6 km out those differences are rounding noise, which
/// changed between the two near planes in 3617 pixels with the ray already from the
/// projection (a sensitivity of its own, not the sky's).
#[test]
fn the_sky_far_from_the_origin_does_not_depend_on_the_near_plane() {
    let (w, h) = (480, 270);
    let aspect = w as f32 / h as f32;
    let sun = Sun::from_angles(160.0, 5.0);
    // 3 km out only 31 pixels (0.024 %) moved between the two near planes before the fix, so
    // the eye sits at 6 km, where they did.
    let eye = Vec3::new(6000.0, 1.7, 6000.0);
    let view = Mat4::look_at_rh(eye, eye + sun.direction, Vec3::Y);
    let quality = Quality {
        ao_samples: 0,
        contact_shadows: false,
        ..Quality::HIGH
    };
    let mut pictures = Vec::new();
    for near in [0.1, 0.01] {
        let proj = perspective(50f32.to_radians(), aspect, near, None);
        let mut r = scene(w, h, quality, (view, proj, eye));
        r.set_sun(&sun);
        r.set_sun_glare(1.0);
        settle(&mut r);
        let p = capture(&mut r, w, h);
        save(&format!("sky-6km-near-{near:.2}"), &p, w, h);
        pictures.push(p);
    }
    let n = box_pixels(&pictures[0], &pictures[1]);
    let share = 100.0 * n as f32 / (w * h) as f32;
    println!(
        "the sky from (6000, 1.7, 6000), near 0.1 m against 0.01 m: {n} of {} pixels ({share:.3} %) differ by more than 8",
        w * h
    );
    assert!(share <= 0.25, "{n} pixels ({share:.3} %) differ");
}

#[test]
fn an_infinite_far_plane_keeps_the_sky_the_ground_and_the_overlay() {
    let (w, h) = (480, 270);
    let aspect = w as f32 / h as f32;
    let (view, _, eye) = demo::spheres_camera(aspect);
    let mut pictures = Vec::new();
    for proj in [
        perspective(50f32.to_radians(), aspect, 0.1, Some(1000.0)),
        perspective(50f32.to_radians(), aspect, 0.01, None),
    ] {
        let mut r = scene(w, h, Quality::HIGH, (view, proj, eye));
        demo::spheres(&mut r);
        settle(&mut r);
        let plain = capture(&mut r, w, h);
        r.set_overlay_lines(&demo::grid_lines(10, 1.0, [40, 40, 48, 200], 1.0));
        let lines = capture(&mut r, w, h);
        let drawn = box_pixels(&lines, &plain);
        pictures.push((plain, drawn));
    }
    let [(a, a_lines), (b, b_lines)] = [pictures[0].clone(), pictures[1].clone()];
    let near = |name: &str, x: [f32; 3], y: [f32; 3]| {
        assert!(
            (0..3).all(|c| (x[c] - y[c]).abs() <= 3.0),
            "{name}: {x:?} vs {y:?}"
        );
    };
    near(
        "the sky",
        mean(&a, w, (0, 0, w, 10)),
        mean(&b, w, (0, 0, w, 10)),
    );
    near(
        "the ground",
        mean(&a, w, (0, h - 20, w, h)),
        mean(&b, w, (0, h - 20, w, h)),
    );
    println!("overlay line pixels: {a_lines} with a far plane, {b_lines} without");
    assert!(
        (a_lines as f32 - b_lines as f32).abs() <= 0.02 * a_lines as f32,
        "{a_lines} vs {b_lines}"
    );
}

/// The same box as the wall's own batch (one indirect multi-draw in the depth pre-pass): on
/// lavapipe the later sub-draw covers the earlier one without a depth test between them (a box
/// 5 m behind the wall is drawn over it), so this is for a GPU, with `--ignored`.
#[test]
#[ignore = "lavapipe draws the sub-draws of one multi-draw over each other, whatever the depth (v17 report)"]
fn a_box_in_one_batch_with_the_wall_stays_hidden_on_a_gpu() {
    let (wall, inside) = (Vec3::new(30.0, 12.0, 1.0), Vec3::new(8.0, 8.0, 0.5));
    let size = (1280, 720);
    let aspect = size.0 as f32 / size.1 as f32;
    let camera = looking(
        Vec3::new(-50.0, 1.7, -400.5),
        Vec3::new(50.0, 0.0, 400.0),
        perspective(50f32.to_radians(), aspect, 0.01, None),
    );
    let mut r = scene(size.0, size.1, Quality::HIGH, camera);
    add_wall(&mut r, wall);
    settle(&mut r);
    let without = capture(&mut r, size.0, size.1);
    let mut counts = Vec::new();
    for gap in [-0.5, 0.12, 5.0] {
        // Single-sided: the wall's pipeline, so the same batch.
        let item = {
            let mut m = MeshData::default();
            m.add_box(
                Vec3::new(-inside.x / 2.0, 0.0, -wall.z + gap),
                Vec3::new(inside.x / 2.0, inside.y, -wall.z + gap + inside.z),
            );
            let mesh = r.add_mesh(&m.mesh()).expect("box mesh");
            let magenta = r.add_material(&material([1.0, 0.0, 1.0]));
            r.add_item(mesh, magenta, &[Mat4::IDENTITY])
        };
        let p = capture(&mut r, size.0, size.1);
        counts.push(box_pixels(&p, &without));
        r.remove_item(item);
    }
    println!("one batch with the wall, gaps -0.5, +0.12, +5 m: {counts:?} pixels of the box show");
    assert!(counts[0] >= 50, "the control shows in {} pixels", counts[0]);
    assert!(
        counts[1] == 0 && counts[2] == 0,
        "the box shows through: {counts:?}"
    );
}
