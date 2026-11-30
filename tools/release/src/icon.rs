//! The icon of the AppImage and of its desktop entry: 256 x 256 pixels, drawn here (a plain house
//! in the colours of the application's page), because the application has no icon of its own.
//! No third-party art. When the application gets an icon of its own, [`pixels`] gives way to
//! it; the PNG is made anew every time.

/// The side of the icon, in pixels.
pub const SIDE: u32 = 256;

/// The background of the application's page (`apps/visioncraft/index.html`): `#0d1219`.
const BACKGROUND: [u8; 3] = [0x0d, 0x12, 0x19];
/// The accent of that page, its loading bar: `#ffc440`.
const HOUSE: [u8; 3] = [0xff, 0xc4, 0x40];

/// The house, in pixels of the icon: the apex of its roof, the height of the roof's base and its
/// half-width there, and two rectangles (left, top, right, bottom): the body and the door.
const APEX: (f64, f64) = (128.0, 48.0);
const BASE: (f64, f64) = (128.0, 80.0);
const BODY: (f64, f64, f64, f64) = (64.0, 128.0, 192.0, 216.0);
const DOOR: (f64, f64, f64, f64) = (112.0, 160.0, 144.0, 216.0);

/// The icon as a PNG: RGBA, 8 bits a channel, [`SIDE`] x [`SIDE`].
pub fn icon() -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, SIDE, SIDE);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|error| format!("cannot start the PNG of the icon: {error}"))?;
        writer
            .write_image_data(&pixels())
            .map_err(|error| format!("cannot write the PNG of the icon: {error}"))?;
    }
    Ok(out)
}

/// The pixels of the icon, row by row: RGBA, opaque. The edges of the house are smooth: every
/// pixel is 4 x 4 samples, and takes the house's colour to the share of samples on it.
pub fn pixels() -> Vec<u8> {
    const SAMPLES: u64 = 4;
    let mut rgba = Vec::with_capacity((SIDE * SIDE * 4) as usize);
    for y in 0..SIDE {
        for x in 0..SIDE {
            let mut on_house = 0u64;
            for sample_y in 0..SAMPLES {
                for sample_x in 0..SAMPLES {
                    let px = f64::from(x) + (sample_x as f64 + 0.5) / SAMPLES as f64;
                    let py = f64::from(y) + (sample_y as f64 + 0.5) / SAMPLES as f64;
                    on_house += u64::from(house(px, py));
                }
            }
            let cover = on_house as f64 / (SAMPLES * SAMPLES) as f64;
            for channel in 0..3 {
                let background = f64::from(BACKGROUND[channel]);
                let house = f64::from(HOUSE[channel]);
                rgba.push((background + (house - background) * cover).round() as u8);
            }
            rgba.push(0xff);
        }
    }
    rgba
}

/// Whether a point of the icon is on the house: a body under a roof, with a door cut out.
fn house(x: f64, y: f64) -> bool {
    let (left, top, right, bottom) = BODY;
    let body = (left..right).contains(&x) && (top..bottom).contains(&y);
    // The roof is a triangle: from its apex it widens downwards, to the half-width of its base.
    let (apex_x, apex_y) = APEX;
    let (base_y, half_base) = BASE;
    let roof = (apex_y..base_y).contains(&y)
        && (x - apex_x).abs() <= (y - apex_y) * half_base / (base_y - apex_y);
    let (left, top, right, bottom) = DOOR;
    let door = (left..right).contains(&x) && (top..bottom).contains(&y);
    (body || roof) && !door
}

#[cfg(test)]
mod tests;
