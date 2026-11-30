//! The icon is a PNG of the right size, the same every time, with the house where it is drawn.

use super::*;

/// The colour of the pixel `(x, y)` of `rgba`, without its alpha.
fn colour(rgba: &[u8], x: u32, y: u32) -> [u8; 3] {
    let at = ((y * SIDE + x) * 4) as usize;
    rgba[at..at + 3].try_into().expect("a colour")
}

#[test]
fn the_icon_is_a_png_of_256_by_256() {
    let png = icon().expect("the icon");
    assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n", "not a PNG");
    // The first chunk is IHDR, 13 bytes: the width, the height, 8 bits a sample, RGBA (6).
    assert_eq!(&png[8..16], b"\0\0\0\x0dIHDR", "{:?}", &png[8..16]);
    let width = u32::from_be_bytes(png[16..20].try_into().unwrap());
    let height = u32::from_be_bytes(png[20..24].try_into().unwrap());
    assert_eq!((width, height), (256, 256));
    assert_eq!(png[24], 8, "the depth");
    assert_eq!(png[25], 6, "the colour type");
    assert_eq!(
        icon().expect("the icon again"),
        png,
        "the icon is not the same every time"
    );
}

#[test]
fn the_house_is_amber_on_the_background_of_the_page() {
    let rgba = pixels();
    assert_eq!(rgba.len(), (SIDE * SIDE * 4) as usize);
    assert_eq!(colour(&rgba, 4, 4), [0x0d, 0x12, 0x19], "a corner");
    assert_eq!(
        colour(&rgba, 250, 250),
        [0x0d, 0x12, 0x19],
        "the other corner"
    );
    assert_eq!(
        colour(&rgba, 80, 200),
        [0xff, 0xc4, 0x40],
        "the body of the house"
    );
    assert_eq!(colour(&rgba, 128, 90), [0xff, 0xc4, 0x40], "the roof");
    assert_eq!(colour(&rgba, 128, 200), [0x0d, 0x12, 0x19], "the door");
    assert_eq!(
        colour(&rgba, 128, 230),
        [0x0d, 0x12, 0x19],
        "under the house"
    );
    assert!(
        rgba.as_chunks::<4>().0.iter().all(|pixel| pixel[3] == 0xff),
        "a transparent pixel"
    );
}
