// The sky: three sources of radiance (kcd/m2, without exposure), chosen by
// g.sky.x, used for the background, the environment cube, the ambient SH
// and the haze colour. The stars and the moon are drawn over it (`stars`,
// `moon_disc`), the sun's disc in fs_sky.
//
// 0. Preetham, Shirley & Smits, "A Practical Analytic Model for Daylight",
//    SIGGRAPH 1999 (Perez luminance distribution, Appendix A). The
//    coefficients come from sky.rs, which is the same model on the CPU.
// 1. The physical sky of Hillaire, "A Scalable and Production Ready Sky and
//    Atmosphere Rendering Technique", EGSR 2020: atmosphere.wgsl renders its
//    sky-view LUT (sky_tex) whenever the sun moves; this file only looks it up.
// 2. An equirectangular HDRI (sky_tex, mipmapped), rotated about the vertical.

// Perez et al. 1993 all-weather distribution, per channel (Y, x, y).
fn perez(cos_theta: f32, gamma: f32, cos_gamma: f32) -> vec3<f32> {
    let a = g.perez[0].xyz;
    let b = g.perez[1].xyz;
    let c = g.perez[2].xyz;
    let d = g.perez[3].xyz;
    let e = g.perez[4].xyz;
    return (1.0 + a * exp(b / cos_theta)) * (1.0 + c * exp(d * gamma) + e * cos_gamma * cos_gamma);
}

// Preetham sky in kcd/m2 (linear sRGB, y up), without the night floor.
fn preetham(dir: vec3<f32>) -> vec3<f32> {
    // Below the horizon the model is undefined: use the horizon, dimmed.
    let cos_theta = max(dir.y, 0.001);
    let cos_gamma = clamp(dot(normalize(vec3<f32>(dir.x, cos_theta, dir.z)), g.sky_dir.xyz), -1.0, 1.0);
    let yxy = g.zenith.xyz * perez(cos_theta, acos(cos_gamma), cos_gamma);
    // CIE xyY -> XYZ -> linear sRGB (IEC 61966-2-1 matrix, D65).
    let big_y = yxy.x;
    let big_x = yxy.y / yxy.z * big_y;
    let big_z = (1.0 - yxy.y - yxy.z) / yxy.z * big_y;
    let rgb = mat3x3<f32>(
        vec3<f32>(3.2406, -0.9689, 0.0557),
        vec3<f32>(-1.5372, 1.8758, -0.2040),
        vec3<f32>(-0.4986, 0.0415, 1.0570),
    ) * vec3<f32>(big_x, big_y, big_z);
    let below = mix(1.0, 0.35, smoothstep(0.0, -0.15, dir.y));
    return max(rgb, vec3<f32>(0.0)) * below * g.zenith.w;
}

// Sky-view LUT parametrisation (shared with atmosphere.wgsl): u is the
// azimuth from the sun's azimuth, 0..pi (the sky is symmetric about the
// sun's vertical plane); v is the elevation, square-root mapped so texels
// crowd at the horizon where the sky changes fastest (Hillaire 2020, sec. 5.3
// uses the same idea).
fn sky_view_uv(dir: vec3<f32>, sun: vec3<f32>) -> vec2<f32> {
    let e = asin(clamp(dir.y, -1.0, 1.0));
    let v = 0.5 + 0.5 * sign(e) * sqrt(abs(e) / (0.5 * PI));
    let a = vec2<f32>(dir.x, dir.z);
    let b = vec2<f32>(sun.x, sun.z);
    let la = length(a);
    let lb = length(b);
    var u = 0.0;
    if la > 1e-5 && lb > 1e-5 {
        u = acos(clamp(dot(a, b) / (la * lb), -1.0, 1.0)) / PI;
    }
    return vec2<f32>(u, 1.0 - v); // texture v runs down: zenith at the top row
}

// Equirectangular lookup: u is the compass azimuth (0.5 = north, -Z;
// 0.75 = east, +X) plus the rotation, v = 0 at the zenith.
fn equirect_uv(dir: vec3<f32>) -> vec2<f32> {
    let azimuth = atan2(dir.x, -dir.z) - g.sky.y;
    let u = fract(azimuth / (2.0 * PI) + 0.5);
    let v = acos(clamp(dir.y, -1.0, 1.0)) / PI;
    return vec2<f32>(u, v);
}

// The physical sky per unit sun illuminance. Both analytic skies are lit from g.sky_dir: the
// sun, or the moon when it outshines the sun's twilight (lib.rs `Lights`). The LUT stores parameter 0
// and 1 at the first and last texel centres (the sampler repeats in u for
// the HDRI; this lookup never reaches the edge, so it does not wrap).
fn sky_view(dir: vec3<f32>) -> vec3<f32> {
    let size = vec2<f32>(textureDimensions(sky_tex));
    let uv = 0.5 / size + sky_view_uv(dir, g.sky_dir.xyz) * (1.0 - 1.0 / size);
    return textureSampleLevel(sky_tex, env_sampler, uv, 0.0).rgb;
}

fn hdri(dir: vec3<f32>, lod: f32) -> vec3<f32> {
    return textureSampleLevel(sky_tex, env_sampler, equirect_uv(dir), lod).rgb * g.sky.z;
}

// Sky radiance in kcd/m2 towards `dir`: above the horizon the chosen source
// (with the night floor under the analytic ones), below it the ground
// radiance from the CPU, or the HDRI's own lower half. `lod`: HDRI mip.
fn sky_kcd(dir: vec3<f32>, lod: f32) -> vec3<f32> {
    let source = u32(g.sky.x + 0.5);
    if source == 2u {
        if dir.y < 0.0 && g.ground.w < 0.5 {
            return g.ground.rgb;
        }
        return hdri(dir, lod);
    }
    if dir.y < 0.0 {
        return ground_kcd(sky_up_sh()) + g.night.rgb;
    }
    var c: vec3<f32>;
    if source == 1u {
        c = sky_view(dir) * g.sky.z + g.night.rgb;
    } else {
        c = preetham(dir) + g.night.rgb;
    }
    let cl = cloud(dir);
    // A lightning flash lights the scene as a bright sky over it would (lib.rs `set_time` redoes
    // the ambient light while it lasts).
    return mist_over(mix(c, cl.rgb, cl.a), dir) + flash_sky();
}

// The sky as seen from the ground through the mist (for the environment and the ambient light, so
// what lights a garden under a mist is the mist): what the layer lets through of the sky, plus
// the sun's light it took out of the beam on the way down (wet.w is the share it left), sent on
// as diffuse light, most of it downwards and forwards: half spread evenly over the sky, half in
// a Henyey-Greenstein glow round the sun (each part carries about half of it to a level
// surface, so the light on the ground is kept: what leaves the beam arrives as sky). The sky's own light is scattered too but stays about
// as bright on average, so it is left as it is. Rain fog alone takes no sun here (its sky is
// already a closed overcast layer).
fn mist_over(c: vec3<f32>, dir: vec3<f32>) -> vec3<f32> {
    if g.mist.x <= 0.0 || dir.y <= 0.0 || g.wet.w >= 1.0 {
        return c;
    }
    let share = max(g.wet.w, 1e-3);
    let top = g.sun_light.rgb / max(g.night.w, 1e-12) / share;
    let down = top * max(g.sun_dir.y, 0.0) * (1.0 - share) * 0.8;
    let gg = 0.6;
    let hg = (1.0 - gg * gg) / (4.0 * PI * pow(1.0 + gg * gg - 2.0 * gg * dot(dir, g.sun_dir.xyz), 1.5));
    return c + down * (0.5 / PI + hg);
}

// ---- clouds over the analytic skies -----------------------------------------

fn cloud_noise(p: vec2<f32>) -> f32 {
    let i = vec2<i32>(floor(p));
    let f = fract(p);
    let u = f * f * (3.0 - 2.0 * f);
    let a = hash2(i);
    let b = hash2(i + vec2<i32>(1, 0));
    let c = hash2(i + vec2<i32>(0, 1));
    let d = hash2(i + vec2<i32>(1, 1));
    return mix(mix(a, b, u.x), mix(c, d, u.x), u.y);
}

fn cloud_fbm(p_in: vec2<f32>) -> f32 {
    var p = p_in;
    var v = 0.0;
    var amp = 0.5;
    for (var k = 0; k < 5; k++) {
        v += amp * cloud_noise(p);
        p = vec2<f32>(p.x * 1.6 - p.y * 1.2, p.x * 1.2 + p.y * 1.6) + vec2<f32>(17.3, 9.1);
        amp *= 0.5;
    }
    return v / 0.97;
}

// The cloud layer seen in `dir` (kcd/m2 and coverage): fractal noise on a plane 1.5 km up,
// drifting with the wind. Fair-weather clouds are lit by the sun (brighter where the cloud
// thins towards it, a forward-scattering glow round the sun) and the sky; an overcast layer
// is an even grey of the sun's diffused light. Their share of the sun goes from the direct
// light (lib.rs `Clouds::sun_share`); here it is put back for the light on the clouds.
// The SH's clear-sky pass (env.wgsl `fs_sh`): no clouds.
var<private> clouds_off: bool = false;

fn cloud(dir: vec3<f32>) -> vec4<f32> {
    let cover = g.clouds.x;
    if clouds_off || cover <= 0.0 || dir.y <= 0.0 {
        return vec4<f32>(0.0);
    }
    // g.clouds.y is how overcast the layer is, 0 (fair-weather clouds) to 1 (a closed grey layer);
    // in between (rain thickening the sky, lib.rs `cloud_state`) both are drawn and mixed.
    let o = g.clouds.y;
    let p = (dir.xz / max(dir.y, 0.04) * 1500.0 + g.clouds.zw) * 0.0011;
    let n = cloud_fbm(p);
    var a_over = 0.0;
    var a_fair = 0.0;
    if o > 0.0 {
        a_over = cover * mix(0.9, 1.0, n);
    }
    if o < 1.0 {
        a_fair = smoothstep(1.0 - cover - 0.06, 1.0 - cover + 0.22, n);
    }
    var a = select(a_fair, a_over, o > 0.5);
    if o > 0.0 && o < 1.0 {
        a = mix(a_fair, a_over, o);
    }
    // A rain sky is closed: no blue shows through by 0.7.
    if g.wet.y > 0.0 {
        a = mix(a, 1.0, smoothstep(0.45, 0.7, g.wet.y) * o);
    }
    // Far clouds thin into the haze at the horizon.
    a *= smoothstep(0.02, 0.15, dir.y);
    if a <= 0.0 {
        return vec4<f32>(0.0);
    }
    // In rain the renderer says how much sun gets through (wet.z).
    let share = select(mix(1.0 - 0.15 * cover, 1.0 - 0.85 * cover, o), g.wet.z, g.wet.y > 0.0);
    let sun = g.sun_light.rgb / max(g.night.w, 1e-12) / max(share, 0.05);
    let high = max(g.sun_dir.y, 0.05);
    let sky = sky_up_sh();
    var rad_over = vec3<f32>(0.0);
    var rad_fair = vec3<f32>(0.0);
    // Where volumetric clouds are drawn, the environment and the ambient light take this layer
    // in their stead: lit as the volumetric layer is, so the garden is not lit by a brighter
    // sky than the one over it (at sunrise under a closed layer, by far).
    let volumetric = g.cloud_vol.x > 0.5;
    let sun_up = select(1.0, smoothstep(-0.08, 0.02, g.sun_dir.y), volumetric);
    if o > 0.0 {
        if volumetric {
            rad_over = volume_base_light() * mix(0.85, 1.05, n);
        } else {
            rad_over = (sun * high * 0.35 + sky * 0.5) / PI * mix(0.8, 1.05, n) * (1.0 + 0.5 * smoothstep(0.1, 0.8, g.wet.y));
        }
    }
    if o < 1.0 {
        let toward = cloud_fbm(p + normalize(g.sun_dir.xz + vec2<f32>(1e-4, 0.0)) * 0.08);
        let lit = clamp(0.6 + (n - toward) * 3.0, 0.3, 1.0);
        let glow = 1.0 + 1.2 * pow(max(dot(dir, g.sun_dir.xyz), 0.0), 12.0);
        rad_fair = (sun * high * lit * glow * 0.85 * sun_up + sky * 0.6) / PI;
    }
    var rad = select(rad_fair, rad_over, o > 0.5);
    if o > 0.0 && o < 1.0 {
        rad = mix(rad_fair, rad_over, o);
    }
    return vec4<f32>(rad, a);
}

// The radiance of a closed layer's base as the volumetric clouds light it (clouds.wgsl `march`,
// for a sample just inside the base of cloud of density 0.5): the sun's light soaked through
// the layer (two-stream), the sky's above it shut out by the layer, and the ground's.
fn volume_base_light() -> vec3<f32> {
    let sun_up = smoothstep(-0.08, 0.02, g.sun_dir.y);
    let mu = max(g.sun_dir.y, 0.05);
    // The whole layer towards the sun (clouds.wgsl `sun_depth`), and straight down for the
    // light diffused through a closed layer.
    let od = g.cloud_wind.z * cloud_dense() * 0.5 * g.cloud_vol.z / mu;
    let slab = od * mix(1.0, mu, g.clouds.y);
    let soaked = max(1.0 / (1.0 + mix(0.3, 0.12, g.clouds.y) * slab) - exp(-od), 0.0);
    let sun = cloud_sun_light() * sun_up * soaked * mu / PI;
    let open = 0.3 + 0.7 * exp(-0.08 * od * max(g.sun_dir.y, 0.25));
    let sky = sky_up_sh() / PI * 0.25 * open * (1.0 - 0.3 * g.clouds.y);
    let ground = g.ground.rgb * (sky_up_sh() + g.sun_light.rgb / max(g.night.w, 1e-12) * max(g.sun_dir.y, 0.0)) / PI * 0.45;
    return sun + sky + ground;
}

// The ground below the horizon under the analytic skies (kcd/m2): a
// Lambertian plane of albedo g.ground.rgb lit by the sun and by `sky_up`,
// the sky's irradiance on a horizontal surface (kcd/m2 * sr). Taking the
// sky light from the sky that is drawn keeps the two in proportion at every
// sun height: in twilight the ground is lit by the dim sky only, not by a
// daylight model extrapolated below the horizon.
fn ground_kcd(sky_up: vec3<f32>) -> vec3<f32> {
    let sun = g.sun_light.rgb * max(g.sun_dir.y, 0.0) / g.night.w;
    return g.ground.rgb * (sky_up + sun) / PI;
}

// `sky_up_sh` (the sky's irradiance on a horizontal surface) is in common.wgsl.

// The volumetric clouds of this view (clouds.wgsl, at a quarter or half of the render size):
// rgb their light (kcd/m2, hazed by the air in front), a what they leave of the sky behind.
// Only the sky pass binds them (lib.rs `sky_pipeline`); read while `g.cloud_vol.x` is set.
@group(2) @binding(0) var cloud_image: texture_2d<f32>;
@group(2) @binding(1) var cloud_sampler: sampler;

// The volumetric clouds at a pixel (render size, top-left origin), from their image, whose
// texel centres sample the same viewport fractions: a cubic B-spline in four bilinear taps
// (Sigg & Hadwiger, "Fast Third-Order Texture Filtering", GPU Gems 2, 2005), so a bright edge
// against the sky does not show the image's texels as steps.
fn volume_clouds(pixel: vec2<f32>) -> vec4<f32> {
    let size = vec2<f32>(textureDimensions(cloud_image));
    let at = pixel * g.viewport.zw * size - 0.5;
    let i = floor(at);
    let f = at - i;
    let w0 = (1.0 - f) * (1.0 - f) * (1.0 - f) / 6.0;
    let w1 = (4.0 - 6.0 * f * f + 3.0 * f * f * f) / 6.0;
    let w3 = f * f * f / 6.0;
    let w2 = 1.0 - w0 - w1 - w3;
    let s0 = w0 + w1;
    let s1 = w2 + w3;
    let p0 = (i - 1.0 + w1 / s0 + 0.5) / size;
    let p1 = (i + 1.0 + w3 / s1 + 0.5) / size;
    return s0.y * (s0.x * textureSampleLevel(cloud_image, cloud_sampler, vec2<f32>(p0.x, p0.y), 0.0)
        + s1.x * textureSampleLevel(cloud_image, cloud_sampler, vec2<f32>(p1.x, p0.y), 0.0))
        + s1.y * (s0.x * textureSampleLevel(cloud_image, cloud_sampler, vec2<f32>(p0.x, p1.y), 0.0)
        + s1.x * textureSampleLevel(cloud_image, cloud_sampler, vec2<f32>(p1.x, p1.y), 0.0));
}

// The background as seen (pre-exposed): the source above the horizon, and
// below it the horizon dimmed (Preetham) or the source as is, never the flat
// ground radiance (the infinite ground plane draws the ground). `vol`: the volumetric clouds
// at this pixel, used instead of the flat layer while they are drawn.
fn background(dir: vec3<f32>, vol: vec4<f32>) -> vec3<f32> {
    let source = u32(g.sky.x + 0.5);
    var c: vec3<f32>;
    if source == 2u {
        c = hdri(dir, 0.0);
    } else {
        if source == 1u {
            let up = vec3<f32>(dir.x, max(dir.y, 0.0), dir.z);
            let below = mix(1.0, 0.35, smoothstep(0.0, -0.15, dir.y));
            c = sky_view(up) * g.sky.z * below + g.night.rgb;
        } else {
            c = preetham(dir) + g.night.rgb;
        }
        // The haze between the eye and the cloud layer (1.5 km up) hides far clouds in the sky
        // behind them, as aerial perspective does: at a clear day's 30 km visibility a cloud
        // 3 degrees up keeps a tenth of its contrast, one 10 degrees up half.
        if g.cloud_vol.x > 0.5 {
            // The moon's dark side hides the stars behind it.
            let seen = 1.0 - moon_cover(dir);
            c = (c + stars(dir) * seen) * vol.a + vol.rgb;
        } else {
            let cl = cloud(dir);
            let through = fog_transmittance(g.camera.y, dir.y, max(1500.0 - g.camera.y, 0.0) / max(dir.y, 0.01));
            c = mix(c + stars(dir) * (1.0 - moon_cover(dir)), cl.rgb, cl.a * through);
        }
    }
    return c * g.night.w;
}

// Stars (kcd/m2) as points of light: one per cell of an equal-area grid over the sky (4096
// cells, so about the 4500 stars a dark sky shows to the naked eye in one hemisphere), at a
// random spot in its cell, of magnitude 6 + 2 log10(u) for a uniform u (the number brighter
// than m grows as 10^(0.5 m), close to the naked-eye count), illuminance 2.54e-6 lux at
// magnitude 0 (Vega), dimmed towards the horizon by 0.25 magnitudes per air mass (a clear
// night's extinction). Each spreads its illuminance over a cone one pixel wide, so it keeps
// its brightness at every resolution and field of view. They are always there: the day sky
// and the exposure hide them as a real sky does, the first ones show in nautical twilight.
// The field's frame is the world's unless a host turns it with the sidereal time
// (`Renderer::set_stars`, g.star_rot), and scales its brightness (g.stars.x); the extinction
// is by the world's horizon. They light nothing: 0.0003 lux in all.
fn stars(dir: vec3<f32>) -> vec3<f32> {
    if dir.y <= 0.0 || u32(g.sky.x + 0.5) == 2u {
        return vec3<f32>(0.0);
    }
    let field = turned(g.star_rot, dir);
    let cells = vec2<f32>(128.0, 32.0);
    let azimuth = atan2(field.z, field.x) / (2.0 * PI) + 0.5;
    let uv = vec2<f32>(azimuth, field.y) * cells;
    // Angular size of one pixel (rad).
    let pixel = 2.0 / (abs(g.proj[1][1]) * g.viewport.y);
    var sum = vec3<f32>(0.0);
    let base = vec2<i32>(floor(uv));
    for (var j = -1; j <= 1; j++) {
        for (var i = -1; i <= 1; i++) {
            let cell = base + vec2<i32>(i, j);
            if cell.y < 0 || cell.y >= 32 {
                continue;
            }
            let wrapped = vec2<i32>((cell.x + 128) % 128, cell.y);
            let at = (vec2<f32>(cell) + vec2<f32>(hash2(wrapped), hash2(wrapped + vec2<i32>(311, 97)))) / cells;
            let a = (at.x - 0.5) * 2.0 * PI;
            let y = at.y;
            let r = sqrt(max(1.0 - y * y, 0.0));
            let star = vec3<f32>(r * cos(a), y, r * sin(a));
            let away = acos(clamp(dot(field, star), -1.0, 1.0)) / pixel;
            if away >= 1.0 {
                continue;
            }
            // The star's elevation in the world (the field's, turned back): its air mass.
            let elevation = turned(vec4<f32>(-g.star_rot.xyz, g.star_rot.w), star).y;
            let u = max(hash2(wrapped + vec2<i32>(17, 513)), 1e-4);
            let magnitude = 6.0 + 2.0 * log(u) / log(10.0) + 0.25 / max(elevation, 0.03);
            let lux = 2.54e-6 * pow(10.0, -0.4 * magnitude);
            // A cone of radius one pixel holding `lux`: peak 3 E / (pi r^2).
            let peak = 3.0 * lux / (PI * pixel * pixel) * (1.0 - away);
            let tint = mix(vec3<f32>(1.0, 0.82, 0.66), vec3<f32>(0.8, 0.88, 1.0), hash2(wrapped + vec2<i32>(7, 1001)));
            sum += tint * peak;
        }
    }
    return sum * 0.001 * g.stars.x;
}

// A direction turned by the quaternion q (xyz the axis' sine, w the cosine): the identity
// gives it back exactly (the star field's frame as drawn).
fn turned(q: vec4<f32>, v: vec3<f32>) -> vec3<f32> {
    if all(q == vec4<f32>(0.0, 0.0, 0.0, 1.0)) {
        return v;
    }
    let t = 2.0 * cross(q.xyz, v);
    return v + q.w * t + cross(q.xyz, t);
}

// ---- the moon ---------------------------------------------------------------

// The sine of the angle between two unit directions. The moon's angles are small (its radius
// is a quarter of a degree, 4.5e-3 rad), and for them the sine stands for the angle itself, to
// 3e-6; so all of the moon's angles are their sines, here and in the globals. A cosine of
// such an angle is no use: it lies within 1.4e-5 of 1, where a 32-bit float resolves 6e-8 and
// a GPU's cos and acos of it far less (on Intel's the disc vanished: cos(radius) came out at
// 1, and every pixel was sent off the disc).
fn sine_between(a: vec3<f32>, b: vec3<f32>) -> f32 {
    return length(cross(a, b));
}

// The share of a pixel covered by a disc whose centre lies `away` from the pixel's direction
// and whose radius is `r` (both the sines of their angles), seen with a square pixel `pixel`
// wide (rad): the pixel as a disc of its own area (radius pixel / sqrt(pi)) and the area where
// the two overlap (the lens) over the pixel's. A disc wider than a pixel is sharp to within a
// pixel, a smaller one is spread over the pixels it touches with all of its light kept: the
// moon neither flickers nor vanishes at a small render size (the sun's disc, always wider, has
// a fixed soft edge).
fn disc_coverage(away: f32, r: f32, pixel: f32) -> f32 {
    let b = pixel * 0.56419;
    let d = min(away, r + b);
    if d <= abs(r - b) {
        return min(1.0, r * r / (b * b));
    }
    let x = (d * d + r * r - b * b) / (2.0 * d * r);
    let y = (d * d + b * b - r * r) / (2.0 * d * b);
    let lens = r * r * acos(clamp(x, -1.0, 1.0)) + b * b * acos(clamp(y, -1.0, 1.0))
        - 0.5 * sqrt(max((-d + r + b) * (d + r - b) * (d - r + b) * (d + r + b), 0.0));
    return clamp(lens / (PI * b * b), 0.0, 1.0);
}

// The angular size of one pixel (rad).
fn pixel_angle() -> f32 {
    return 2.0 / (abs(g.proj[1][1]) * g.viewport.y);
}

// The share of the moon's disc over a direction (0 without a moon, and well off the disc,
// where no pixel's reach meets it): what it hides of the sky.
fn moon_cover(dir: vec3<f32>) -> f32 {
    if g.moon_light.w <= 0.0 {
        return 0.0;
    }
    let away = sine_between(dir, g.moon_dir.xyz);
    if away > g.moon_dir.w + 2.0 * pixel_angle() {
        return 0.0;
    }
    return disc_coverage(away, g.moon_dir.w, pixel_angle());
}

// The moon's disc towards `dir` (pre-exposed radiance): nothing off it. On it the lit part at
// the disc's luminance (g.moon_light.w, the illuminance over the lit share of the disc), the
// rest dark. The phase: a sphere lit from the sun's side. In the disc's coordinates `p` (the
// direction's offset from the moon's centre in disc radii; a point of the visible hemisphere is
// (p, z) with z = sqrt(1 - |p|^2) towards the viewer), the sun lies towards (s sin a, 0, cos a)
// with s the sun's place in the sky projected on the disc's plane and a the phase angle (cos a
// = 2k - 1 for the lit fraction k): a point is lit when x sin a + z cos a > 0. So the full
// moon (a = 0) is lit all over, the quarter (a = 90 degrees) on the sun's side, and the new
// moon never. The sun's side comes from the CPU (g.moon_side): the sun's direction is not in
// these globals when the moon is the light (g.sun_dir is then the moon's own). A disc a few
// pixels across draws its phase where the pixel lies; a smaller one, which cannot resolve it,
// the lit share of its whole area.
fn moon_disc(dir: vec3<f32>) -> vec3<f32> {
    let m = g.moon_dir.xyz;
    // The disc's radius and the pixel's distance from its centre, as sines (sine_between).
    let sin_r = g.moon_dir.w;
    let away = sine_between(dir, m);
    if away > sin_r + 2.0 * pixel_angle() {
        return vec3<f32>(0.0);
    }
    let cover = disc_coverage(away, sin_r, pixel_angle());
    if cover <= 0.0 {
        return vec3<f32>(0.0);
    }
    let p = (dir - m * dot(dir, m)) / sin_r;
    let z = sqrt(max(1.0 - dot(p, p), 0.0));
    let lit_at = smoothstep(0.0, clamp(pixel_angle() / sin_r, 0.01, 1.0), dot(p, g.moon_side.xyz) * g.moon_phase.y + z * g.moon_phase.x);
    let k = 0.5 * (1.0 + g.moon_phase.x);
    return g.moon_light.rgb * g.moon_light.w * mix(k, lit_at, smoothstep(1.5, 4.0, sin_r / pixel_angle())) * cover;
}

struct SkyOut {
    @builtin(position) clip: vec4<f32>,
}

@vertex
fn vs_sky(@builtin(vertex_index) i: u32) -> SkyOut {
    // On the far plane: the depth test leaves the sky wherever something nearer was drawn.
    var c = fullscreen(i);
    c.z = FAR_DEPTH;
    return SkyOut(c);
}

@fragment
fn fs_sky(in: SkyOut) -> @location(0) vec4<f32> {
    let ndc = vec2<f32>(in.clip.x * g.viewport.z * 2.0 - 1.0, 1.0 - in.clip.y * g.viewport.w * 2.0);
    var dir = normalize(ndc_ray(ndc));
    if is_ortho() {
        // A plan or elevation: one plain backdrop along the view axis.
        dir = -normalize(vec3<f32>(g.view[0][2], g.view[1][2], g.view[2][2]));
    }
    var vol = vec4<f32>(0.0, 0.0, 0.0, 1.0);
    if g.cloud_vol.x > 0.5 {
        vol = volume_clouds(in.clip.xy);
    }
    var color = background(dir, vol);
    // Sun disc with a soft, slightly limb-darkened edge. Its luminance is the
    // sun's illuminance over the disc's solid angle (clamped on the CPU).
    let cos_sun = dot(dir, g.sun_dir.xyz);
    let edge = smoothstep(g.sun_light.w - 2e-5, g.sun_light.w + 2e-5, cos_sun);
    let tint = g.sun_light.rgb / max(dot(g.sun_light.rgb, vec3<f32>(0.2126, 0.7152, 0.0722)), 1e-9);
    var behind = select(0.0, cloud(dir).a, u32(g.sky.x + 0.5) != 2u);
    if g.cloud_vol.x > 0.5 {
        behind = 1.0 - vol.a;
    }
    color += tint * g.sun_dir.w * edge * mix(0.6, 1.0, smoothstep(g.sun_light.w, 1.0, cos_sun)) * (1.0 - behind);
    // The moon: its disc with its phase, behind the same clouds (the moon is the light when the
    // sun is down, and then the sun's disc above is not drawn: g.sun_dir.w is 0).
    if g.moon_light.w > 0.0 {
        color += moon_disc(dir) * (1.0 - behind);
    }
    // Haze to infinity below the horizon, and above it over a band that grows with the haze:
    // the sky models already carry clear air's scattering, so on a clear day (0.13 / km) the
    // band is under a degree and the horizon stays a line, while a hazy day (2.5 / km and up)
    // dissolves the horizon over 14 degrees as before. Hazing a clear sky's horizon to the
    // environment's colour put a grey band between a clear sea or land and the sky.
    if g.fog.x > 0.0 {
        let transmit = fog_transmittance(g.camera.y, dir.y, 1e9);
        let hazed = color * transmit + fog_inscatter(dir, 1.0) * (1.0 - transmit);
        let band = 0.25 * clamp(g.fog.x * 1000.0 / 2.5, 0.0, 1.0);
        color = mix(hazed, color, smoothstep(-0.02, band, dir.y));
    }
    // Mist and rain fog over the whole sky: it lies low, so the sky overhead shows through a thin
    // veil while the horizon dissolves into it (the sky models carry none of it).
    if g.mist.x > 0.0 {
        let transmit = exp(-mist_depth(g.camera.y, dir.y, 1e9));
        color = color * transmit + mist_inscatter(dir) * (1.0 - transmit);
    }
    // Lightning: the flash lighting the clouds and the rain over the whole sky, and its bolt.
    if g.bolt.z > 0.0 && dir.y > -0.1 {
        color += flash_sky() * (0.6 * g.night.w * smoothstep(-0.1, 0.1, dir.y));
    }
    if g.bolt.y > 0.0 && !is_ortho() {
        // Kept within half-float range at any exposure.
        color += min(lightning_bolt(dir) * g.night.w, vec3<f32>(3e4));
    }
    return vec4<f32>(color, 1.0);
}

// ---- a lightning bolt (lightning.rs) ----------------------------------------

fn bolt_random(seed: u32, k: u32) -> f32 {
    return unit(pcg(seed + k * 7919u));
}

// The closest approach of the view ray along `dir` to the segment a-b (world): its distance
// from the ray over the distance along it (an angle, rad), and that distance along it (m).
fn ray_to_segment(dir: vec3<f32>, a: vec3<f32>, b: vec3<f32>) -> vec2<f32> {
    let u = b - a;
    let w0 = g.camera.xyz - a;
    let bu = dot(dir, u);
    let c = dot(u, u);
    let d = dot(dir, w0);
    let e = dot(u, w0);
    let t = clamp((e - bu * d) / max(c - bu * bu, 1e-6), 0.0, 1.0);
    let q = a + u * t;
    let s = max(dot(dir, q - g.camera.xyz), 1.0);
    return vec2<f32>(length(g.camera.xyz + dir * s - q) / s, s);
}

// A lightning bolt seen in `dir` (kcd/m2): a channel from the cloud base under the flash down
// to the ground, jagged by a random walk that keeps returning to the straight line, with two
// branches that fade, all from the bolt's seed. Its core is far brighter than anything in the
// sky and about a pixel wide; a glow round it, and a wide halo where the haze and the rain fog
// scatter its light (the core dimmed by them as they hide it).
fn lightning_bolt(dir: vec3<f32>) -> vec3<f32> {
    let seed = u32(g.bolt.x);
    let top = vec3<f32>(g.flash.x, g.cloud_vol.y, g.flash.z);
    let height = max(top.y - g.bolt.w, 100.0);
    let bottom = vec3<f32>(
        top.x + (bolt_random(seed, 1u) - 0.5) * 0.6 * height,
        g.bolt.w,
        top.z + (bolt_random(seed, 2u) - 0.5) * 0.6 * height,
    );
    // The angle one pixel spans.
    let pixel = 2.0 / (abs(g.proj[1][1]) * g.viewport.y);
    var core = 0.0;
    var glow = 0.0;
    var depth = 1e9;
    var nearest = 1e9;
    var a = top;
    var off = vec3<f32>(0.0);
    let n = 22u;
    for (var i = 1u; i <= n; i++) {
        off = off * 0.55 + (vec3<f32>(bolt_random(seed, 10u + 3u * i), 0.3 * bolt_random(seed, 11u + 3u * i), bolt_random(seed, 12u + 3u * i)) - 0.5) * (0.2 * height);
        var b = mix(top, bottom, f32(i) / f32(n)) + off;
        if i == n {
            b = bottom;
        }
        let r = ray_to_segment(dir, a, b);
        let x = r.x / pixel;
        core = max(core, exp(-x * x));
        glow += 1.0 / (1.0 + x * x / 36.0);
        nearest = min(nearest, x);
        depth = min(depth, r.y);
        // Two branches, from a quarter and from halfway down, fading as they go.
        if i == n / 4u || i == n / 2u {
            var c = b;
            var side = normalize(vec3<f32>(bolt_random(seed, 90u + i) - 0.5, 0.0, bolt_random(seed, 91u + i) - 0.5) + vec3<f32>(1e-3));
            for (var k = 1u; k <= 8u; k++) {
                let jag = (vec3<f32>(bolt_random(seed, 100u + 7u * i + 3u * k), 0.0, bolt_random(seed, 101u + 7u * i + 3u * k)) - 0.5) * 0.1;
                let d = c + (side * 0.06 + jag + vec3<f32>(0.0, -0.045, 0.0)) * height;
                let rb = ray_to_segment(dir, c, d);
                let xb = rb.x / pixel;
                let fade = 1.0 - f32(k) / 9.0;
                core = max(core, exp(-xb * xb * 1.5) * fade);
                glow += fade * 0.5 / (1.0 + xb * xb / 36.0);
                c = d;
            }
        }
        a = b;
    }
    if nearest > 400.0 {
        return vec3<f32>(0.0);
    }
    var through = fog_transmittance(g.camera.y, dir.y, depth);
    if g.mist.x > 0.0 {
        through *= exp(-mist_depth(g.camera.y, dir.y, depth));
    }
    let tint = vec3<f32>(0.8, 0.85, 1.0);
    let s = g.bolt.y;
    let halo = (1.0 - through) / (1.0 + nearest * nearest / 900.0);
    // A channel is some 10^4 kcd/m2 (Rakov & Uman 2003): it shows through rain that hides
    // everything else at that distance (here through at most an optical depth of six).
    let channel = max(through, 0.0025) * 2e4 * core;
    return tint * s * (channel + through * 4.0 * min(glow, 4.0) + 1.5 * halo);
}
