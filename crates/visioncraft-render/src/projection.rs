//! The camera's projection: what a host gives `Renderer::set_camera`, and what the renderer
//! does with it on the GPU.
//!
//! `set_camera` takes a standard projection with depth 0..1 (`Mat4::perspective_rh`,
//! `perspective_infinite_rh` or `orthographic_rh`), and the renderer keeps that matrix for
//! every computation on the CPU: culling, the shadow cascades' near and far planes, the
//! water ranking, LOD. The depth buffer the GPU fills is reversed-Z ([`reverse_z`]): 0 at the
//! far plane and 1 at the near one. A `Depth32Float` buffer so resolves about 2^-24 x distance
//! at any distance and any near plane, where a standard one resolves 2^-24 x distance^2 / near
//! plane. A host may then draw from 1 cm from the eye with an infinite far plane ([`perspective`]
//! without a far plane), and [`depth_resolution`] says how close two surfaces can lie at a
//! distance and still be told apart.

use glam::{Mat4, Vec4};

use crate::shadow;

/// The camera's projection as the GPU gets it (`Globals.proj`, `view_proj` and
/// `inv_view_proj`): `proj` with its depth turned round, each column's z replaced by its
/// w minus its z, so that a point's clip z' = w - z and the depth buffer holds 0 at the far
/// plane and 1 at the near one.
///
/// Exact for glam's projections, column by column: x and y have z = w = 0; a perspective's
/// third column (r, -1) becomes (-1 - r, -1) and its fourth (r x near, 0) becomes -r x near;
/// an orthographic one counts down from 1. `reverse_z(perspective_infinite_rh(f, a, n))` is
/// `perspective_infinite_reverse_rh(f, a, n)` bit for bit. The host's own matrix stays the
/// CPU's ([`crate::Renderer::set_camera`]), where the depth still reads 0..1.
pub(crate) fn reverse_z(proj: Mat4) -> Mat4 {
    let flip = |c: Vec4| Vec4::new(c.x, c.y, c.w - c.z, c.w);
    Mat4::from_cols(
        flip(proj.x_axis),
        flip(proj.y_axis),
        flip(proj.z_axis),
        flip(proj.w_axis),
    )
}

/// A camera projection for `set_camera`, right-handed with depth 0..1 and the vertical field
/// of view `fov_y` in radians. Without a far plane it is `Mat4::perspective_infinite_rh`,
/// which with the renderer's reversed depth buffer is as exact at 5 km as at 1 m (recommended
/// once the near plane is under about 5 cm); with one, `Mat4::perspective_rh`.
pub fn perspective(fov_y: f32, aspect: f32, near: f32, far: Option<f32>) -> Mat4 {
    match far {
        Some(far) => Mat4::perspective_rh(fov_y, aspect, near, far),
        None => Mat4::perspective_infinite_rh(fov_y, aspect, near),
    }
}

/// The smallest gap between two surfaces along the view axis that the camera's depth buffer
/// still tells apart at `distance` metres, for the camera `proj` (`set_camera`'s, depth 0..1):
/// one step of the buffer's 32-bit float at the depth of `distance`, back in metres. A
/// perspective camera resolves about 2^-24 x distance there, whatever its near plane; an
/// orthographic one the same step over its whole depth range. Infinite beyond a finite far
/// plane, where nothing is drawn.
pub fn depth_resolution(proj: Mat4, distance: f32) -> f32 {
    let p = reverse_z(proj);
    let c = p * Vec4::new(0.0, 0.0, -distance, 1.0);
    let z = c.z / c.w;
    if z.is_nan() || z <= 0.0 {
        return f32::INFINITY;
    }
    // One step of an f32 above a positive value: the next one up.
    let step = f32::from_bits(z.to_bits() + 1) - z;
    if shadow::is_orthographic(proj) {
        step / p.z_axis.z.abs()
    } else {
        step * distance * distance / p.w_axis.z
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use glam::Vec3;

    fn bits(m: Mat4) -> [u32; 16] {
        m.to_cols_array().map(f32::to_bits)
    }

    /// Depth (0..1) of a point `d` metres along the view axis, as `m` maps it.
    fn depth(m: Mat4, d: f32) -> f32 {
        let c = m * Vec4::new(0.0, 0.0, -d, 1.0);
        c.z / c.w
    }

    #[test]
    fn reverse_z_of_an_infinite_perspective_is_glams_reversed_one() {
        for (fov, aspect, near) in [(1.0, 1.5, 0.01), (0.8727, 1.7778, 0.1), (1.2, 0.6, 5.0)] {
            let reversed = reverse_z(Mat4::perspective_infinite_rh(fov, aspect, near));
            assert_eq!(
                bits(reversed),
                bits(Mat4::perspective_infinite_reverse_rh(fov, aspect, near)),
                "{fov} {aspect} {near}"
            );
            // Near is 1 exactly, and the depth falls off towards 0 with the distance.
            assert_eq!(depth(reversed, near), 1.0);
            assert!(depth(reversed, 1e12) < 1e-9);
            assert!(depth(reversed, 1e12) > 0.0);
        }
    }

    /// Every column keeps its x, y and w, and its z is exactly w - z: the planes stay where
    /// they were (near 1, far 0), and a point in between has the depth the standard buffer
    /// lacks to 1.
    #[test]
    fn reverse_z_is_exact_for_glams_perspective() {
        let plain = Mat4::perspective_rh(40f32.to_radians(), 1.5, 0.1, 3000.0);
        let view = Mat4::look_at_rh(Vec3::new(1.0, 1.6, 9.0), Vec3::new(1.0, 1.0, 0.0), Vec3::Y);
        // A thin lens seen through a point of its aperture: the frustum is sheared (still.rs).
        let (_, off_centre, _) =
            crate::still::lens_view((view, plain, Vec3::ZERO), (0.004, -0.003), 4.0);
        let cases = [
            (Mat4::perspective_rh(1.0, 1.5, 0.1, 3000.0), 0.1, 3000.0),
            (
                Mat4::perspective_rh(0.9, 1.78, 0.01, 20000.0),
                0.01,
                20000.0,
            ),
            (off_centre, 0.1, 3000.0),
        ];
        for (p, near, far) in cases {
            let r = reverse_z(p);
            for (was, now) in [
                (p.x_axis, r.x_axis),
                (p.y_axis, r.y_axis),
                (p.z_axis, r.z_axis),
                (p.w_axis, r.w_axis),
            ] {
                assert_eq!((now.x, now.y, now.w), (was.x, was.y, was.w));
                assert_eq!(now.z, was.w - was.z);
            }
            assert!(
                (depth(r, near) - 1.0).abs() < 1e-6,
                "near: {}",
                depth(r, near)
            );
            assert!(depth(r, far).abs() < 1e-6, "far: {}", depth(r, far));
            assert!(depth(r, far * 2.0) < 0.0, "beyond the far plane");
            for d in [0.5, 10.0, 250.0, 1500.0] {
                let want = 1.0 - depth(p, d);
                assert!(
                    (depth(r, d) - want).abs() < 1e-6,
                    "{d} m: {} vs {want}",
                    depth(r, d)
                );
            }
        }
    }

    #[test]
    fn reverse_z_flips_the_depth() {
        let p = Mat4::perspective_rh(1.0, 1.5, 0.1, 3000.0);
        let r = reverse_z(p);
        assert!((depth(r, 0.1) - 1.0).abs() < 1e-6);
        assert!(depth(r, 3000.0).abs() < 1e-6);
        assert!((depth(r, 10.0) - (1.0 - depth(p, 10.0))).abs() < 1e-6);
        // A plan's orthographic projection counts down from 1 the same way.
        let o = Mat4::orthographic_rh(-20.0, 20.0, -12.0, 12.0, 0.1, 500.0);
        let ro = reverse_z(o);
        assert!((depth(ro, 0.1) - 1.0).abs() < 1e-6);
        assert!(depth(ro, 500.0).abs() < 1e-6);
        for d in [100.0, 250.0, 400.0] {
            assert!((depth(ro, d) - (1.0 - depth(o, d))).abs() < 1e-6, "{d} m");
        }
    }

    #[test]
    fn perspective_without_far_is_infinite() {
        assert_eq!(
            bits(perspective(1.0, 1.5, 0.01, None)),
            bits(Mat4::perspective_infinite_rh(1.0, 1.5, 0.01))
        );
        assert_eq!(
            bits(perspective(1.0, 1.5, 0.01, Some(3000.0))),
            bits(Mat4::perspective_rh(1.0, 1.5, 0.01, 3000.0))
        );
    }

    #[test]
    fn depth_resolution_is_about_2_pow_minus_24_times_the_distance() {
        let proj = perspective(1.0, 1.5, 0.01, None);
        let unit = |d: f32| f64::from(2.0f32.powi(-24) * d);
        for d in [1.0, 100.0, 400.0, 2000.0, 5000.0] {
            let r = f64::from(depth_resolution(proj, d));
            assert!(r > unit(d) / 2.0 && r < unit(d) * 4.0, "{d} m: {r:e}");
        }
        // The standard buffer's gap at 400 m with this near plane is 2^-24 x 400^2 / 0.01 = 0.95 m.
        let standard = f64::from(2.0f32.powi(-24)) * 400.0 * 400.0 / 0.01;
        assert!(f64::from(depth_resolution(proj, 400.0)) < standard / 100.0);
        // A finite far plane of 20 km still keeps it under a millimetre at 2 km, and nothing
        // is drawn beyond it (the far plane the f32 matrix encodes: with so wide a ratio glam
        // rounds it by a few per cent, which is why the infinite one is preferred).
        let finite = Mat4::perspective_rh(1.0, 1.5, 0.01, 20000.0);
        assert!(depth_resolution(finite, 2000.0) < 0.001);
        let (_, far) = shadow::near_far(finite);
        assert!(depth_resolution(finite, far * 1.01).is_infinite());
        // An orthographic buffer has one step of the 32-bit float over its whole range: the
        // step at the depth itself (in the near half of the range 2^-24, under its middle
        // 2^-25).
        let ortho = Mat4::orthographic_rh(-20.0, 20.0, -12.0, 12.0, 0.1, 500.0);
        for d in [1.0, 100.0, 200.0] {
            let r = depth_resolution(ortho, d);
            assert!((r - 499.9 * 2.0f32.powi(-24)).abs() < 1e-6, "{d} m: {r:e}");
        }
        let middle = depth_resolution(ortho, 300.0);
        assert!(
            (middle - 499.9 * 2.0f32.powi(-25)).abs() < 1e-7,
            "{middle:e}"
        );
        assert!(depth_resolution(ortho, 600.0).is_infinite());
    }
}
