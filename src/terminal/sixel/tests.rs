use std::collections::HashMap;

use super::*;

/// What a Sixel draws: its width and the color of each pixel, `None` where it
/// leaves the cell alone.
fn draw(sixel: &[u8]) -> (usize, Vec<Option<[u8; 3]>>) {
    let text = std::str::from_utf8(sixel).unwrap();
    let body = text
        .strip_prefix("\x1bP0;1;0q\"1;1;")
        .and_then(|text| text.strip_suffix("\x1b\\"))
        .unwrap();
    let size_end = body.find('#').unwrap_or(body.len());
    let (width, height) = body[..size_end].split_once(';').unwrap();
    let (width, height): (usize, usize) = (width.parse().unwrap(), height.parse().unwrap());
    let mut pixels = vec![None; width * height];
    let (mut palette, mut color) = (HashMap::new(), 0);
    let (mut x, mut top, mut repeat) = (0, 0, 1);
    let mut rest = &body[size_end..];
    while let Some(symbol) = rest.chars().next() {
        rest = &rest[1..];
        let digits = |text: &str| {
            text.find(|c: char| !c.is_ascii_digit())
                .unwrap_or(text.len())
        };
        match symbol {
            '#' => {
                let end = rest
                    .find(|c: char| !c.is_ascii_digit() && c != ';')
                    .unwrap_or(rest.len());
                let values: Vec<usize> =
                    rest[..end].split(';').map(|v| v.parse().unwrap()).collect();
                rest = &rest[end..];
                color = values[0];
                if let [_, 2, red, green, blue] = values[..] {
                    let byte = |percent: usize| (percent * 255 / 100) as u8;
                    palette.insert(color, [byte(red), byte(green), byte(blue)]);
                }
            }
            '!' => {
                let end = digits(rest);
                repeat = rest[..end].parse().unwrap();
                rest = &rest[end..];
            }
            '$' => x = 0,
            '-' => (x, top) = (0, top + 6),
            bits => {
                for _ in 0..std::mem::replace(&mut repeat, 1) {
                    for row in (0..6).filter(|row| (bits as u8 - b'?') >> row & 1 == 1) {
                        pixels[(top + row) * width + x] = Some(palette[&color]);
                    }
                    x += 1;
                }
            }
        }
    }
    (width, pixels)
}

fn near(pixel: Option<[u8; 3]>, expected: [u8; 3]) -> bool {
    pixel.is_some_and(|pixel| pixel.iter().zip(expected).all(|(a, b)| a.abs_diff(b) <= 4))
}

/// The commands `kitty_graphics` writes: an upload in two pieces.
fn upload(id: u32, format: u32, (width, height): (u32, u32), data: &[u8]) -> Vec<u8> {
    let (first, rest) = data.split_at(data.len() / 6 * 3);
    let (first, rest) = (crate::base64_encode(first), crate::base64_encode(rest));
    format!(
        "\x1b_Ga=t,t=d,f={format},s={width},v={height},i={id},q=2,m=1;{first}\x1b\\\
         \x1b_Gm=0;{rest}\x1b\\"
    )
    .into_bytes()
}

fn display(id: u32, placement: u32, area: Rect, extra: &str) -> Vec<u8> {
    format!(
        "\x1b[{};{}H\x1b_Ga=p,i={id},p={placement},c={},r={},z=0,C=1,q=2{extra};\x1b\\",
        area.y + 1,
        area.x + 1,
        area.width,
        area.height
    )
    .into_bytes()
}

/// A host whose 20×10 screen shows a letter per row, and red|blue as image 7.
fn host() -> Host {
    let mut host = Host::default();
    host.painted(&screen(), true, (20, 10));
    let half = |color: [u8; 3]| std::iter::repeat_n(color, 8);
    let row = half([255, 0, 0]).chain(half([0, 0, 255]));
    let pixels = std::iter::repeat_n(row, 8).flatten().flatten();
    host.apply(&upload(7, 24, (16, 8), &pixels.collect::<Vec<u8>>()));
    host
}

fn screen() -> Vec<(u16, u16, Cell)> {
    (0..10)
        .flat_map(|y| (0..20).map(move |x| (x, y)))
        .map(|(x, y)| {
            let mut cell = Cell::default();
            cell.set_char((b'a' + y as u8) as char);
            (x, y, cell)
        })
        .collect()
}

fn flushed(host: &mut Host) -> String {
    let mut out = Vec::new();
    host.flush(&mut out).unwrap();
    String::from_utf8(out).unwrap()
}

const AREA: Rect = Rect::new(2, 1, 4, 3);

#[test]
fn only_windows_terminal_itself_gets_sixel() {
    let detect = |set: &[&str]| is_windows_terminal(|name| set.contains(&name));
    assert!(detect(&["WT_SESSION"]));
    assert!(!detect(&[]));
    assert!(!detect(&["WT_SESSION", "TERM_PROGRAM"]), "started from it");
    assert!(!detect(&["WT_SESSION", "LUVUS_ENV"]), "nested in a pane");
}

#[test]
fn a_placed_image_fills_its_cells_once() {
    let mut host = host();
    host.apply(&display(7, 1, AREA, ""));
    let out = flushed(&mut host);
    let sixel = out
        .strip_prefix("\x1b7\x1b[2;3H")
        .and_then(|out| out.strip_suffix("\x1b8"))
        .unwrap();
    let (width, pixels) = draw(sixel.as_bytes());
    assert_eq!(
        (width, pixels.len() / width),
        (40, 60),
        "4×3 cells of 10×20"
    );
    for row in pixels.chunks(width) {
        assert!(row[..20].iter().all(|pixel| near(*pixel, [255, 0, 0])));
        assert!(row[20..].iter().all(|pixel| near(*pixel, [0, 0, 255])));
    }
    assert_eq!(flushed(&mut host), "", "nothing changed");
}

#[test]
fn an_image_never_reaches_past_its_own_rows() {
    // 1×20 pixels are not whole Sixel bands; a longer image would scroll.
    let mut host = host();
    host.apply(&display(7, 1, Rect::new(0, 9, 2, 1), ""));
    let out = flushed(&mut host);
    assert!(out.contains("\"1;1;20;18"), "{out}");
    host.apply(&display(7, 2, Rect::new(0, 9, 2, 2), ""));
    host.apply(&display(7, 3, Rect::new(19, 0, 2, 1), ""));
    assert_eq!(flushed(&mut host), "", "outside the screen");
}

#[test]
fn a_crop_shows_only_that_part() {
    let mut host = host();
    host.apply(&display(7, 1, AREA, ",x=8,w=8"));
    let out = flushed(&mut host);
    let start = out.find("\x1bP").unwrap();
    let (_, pixels) = draw(out[start..].strip_suffix("\x1b8").unwrap().as_bytes());
    assert!(pixels.iter().all(|pixel| near(*pixel, [0, 0, 255])));
}

#[test]
fn a_removed_image_gives_its_cells_back() {
    for delete in ["d=i,i=7,p=1", "d=i,i=7", "d=I,i=7"] {
        let mut host = host();
        host.apply(&display(7, 1, AREA, ""));
        flushed(&mut host);
        host.apply(format!("\x1b_Ga=d,{delete},q=2;\x1b\\").as_bytes());
        let out = flushed(&mut host);
        assert!(!out.contains("\x1bP"), "{delete}: no image left");
        for (row, text) in [(2, "bbbb"), (3, "cccc"), (4, "dddd")] {
            assert!(out.contains(&format!("\x1b[{row};3H")), "{delete}: {out:?}");
            assert!(out.contains(text), "{delete}: {out:?}");
        }
        assert_eq!(flushed(&mut host), "");
        // Only `I` frees the pixels.
        host.apply(&display(7, 1, AREA, ""));
        assert_eq!(flushed(&mut host).is_empty(), delete == "d=I,i=7");
    }
}

#[test]
fn a_moved_image_leaves_nothing_behind() {
    let mut host = host();
    host.apply(&display(7, 1, AREA, ""));
    flushed(&mut host);
    host.apply(b"\x1b_Ga=d,d=i,i=7,p=1,q=2;\x1b\\");
    host.apply(&display(7, 1, Rect { y: 2, ..AREA }, ""));
    let out = flushed(&mut host);
    let image = out.find("\x1bP").unwrap();
    assert!(out[..image].contains("bbbb"), "old cells first: {out:?}");
    assert!(out[..image].ends_with("\x1b[3;3H"));
}

#[test]
fn text_over_an_image_draws_it_again() {
    let mut host = host();
    host.apply(&display(7, 1, AREA, ""));
    flushed(&mut host);
    let cell = |x, y| vec![(x, y, Cell::new("z"))];
    host.painted(&cell(6, 1), false, (20, 10));
    assert_eq!(flushed(&mut host), "", "beside it");
    host.painted(&cell(5, 3), false, (20, 10));
    assert!(flushed(&mut host).contains("\x1bP"), "inside it");
}

#[test]
fn a_cleared_screen_forgets_every_image() {
    let mut host = host();
    host.apply(&display(7, 1, AREA, ""));
    host.painted(&screen(), true, (20, 10));
    assert_eq!(flushed(&mut host), "");
    assert!(host.images.is_empty() && host.encoded.is_empty());
}

#[test]
fn wide_characters_are_restored_whole() {
    let mut host = host();
    host.painted(&[(2, 1, Cell::new("漢"))], false, (20, 10));
    host.apply(&display(7, 1, AREA, ""));
    host.apply(b"\x1b_Ga=d,d=i,i=7,q=2;\x1b\\");
    let out = flushed(&mut host);
    assert!(out.contains('漢') && out.contains("bb") && !out.contains("bbb"));
}

#[test]
fn png_images_and_transparency_are_drawn() {
    let png = crate::clipboard_image::encode_rgba_png(8, 8, |x, _| {
        [0, 200, 0, if x < 4 { 0 } else { 255 }]
    })
    .unwrap();
    let mut host = host();
    host.apply(&upload(9, 100, (8, 8), &png));
    host.apply(&display(9, 1, AREA, ""));
    let out = flushed(&mut host);
    let start = out.find("\x1bP").unwrap();
    let (width, pixels) = draw(out[start..].strip_suffix("\x1b8").unwrap().as_bytes());
    for row in pixels.chunks(width) {
        assert!(row[..20].iter().all(Option::is_none), "the cell shows");
        assert!(row[20..].iter().all(|pixel| near(*pixel, [0, 200, 0])));
    }
}

// 16×12 PNGs written by other encoders. `RGB` and `RGBA16` use every filter.
const RGB: &str =
    "iVBORw0KGgoAAAANSUhEUgAAABAAAAAMCAIAAADkharWAAAA90lEQVR42p3PLW4CURSG4XeY/zu0II6pISQ1Y5oQTA2CGgxmNApxdINETqorUNUsgSWMPHIWUMESWEJvr23TTJo84pov574AU5jDAtbQwB4O0MIJznCBDnq4wg0ixA+i4UZ+gPiZf8RIgqRIhuRIgZSIQypkjNwh98gkpqZwo8LFQRKkQRbkQRGUXvJ9wX+MEcSQDKBMNZ2rW+hkrdLow15nB31stT7p01mXF33udNXry1U3N91GHH10Ntw/onf8XVk4F1TB+Gd0ChnkUED5G2Nqbm6ysNna6saWe1sdbNNac7Ld2fRir50de3u72vvNPiI+fXQ13Bcs5T1FVRdRRAAAAABJRU5ErkJggg==";
const RGBA16: &str =
    "iVBORw0KGgoAAAANSUhEUgAAABAAAAAMEAYAAAA7d+HCAAAA20lEQVR42uXSrQ3CcBDG4QOaQFCIDoBEkv8EjIBGkbw3ABLZERiBERgBeZIBEIxQvr8p4fo2bNCKvuaXnDrxiEDQRoae94O+942h94WR94mx94Gp946Z94bEe8XCe8HSe8bKe8Lae8TGe8DOu0fqTdEQxPkD8lsmZbcpEku+atqSMAhRSEJHun4ou9H/o6oGJUIlQiVCJUIlQiVCJUIlQiVCJUIlQiVCJUIlQiVCLRDOa49wUnuERoRGhEaERoRGhEaERoRGhEaERoRGhEaERoRGhEaEViDcVorwC0MR4+1Y+5G2AAAAAElFTkSuQmCC";
const PALETTE: &str =
    "iVBORw0KGgoAAAANSUhEUgAAABAAAAAMAgMAAAAWidUSAAAADFBMVEX/AAAA/wAAAP8JCAei0mLAAAAAA3RSTlP/gAB/bWh4AAAAGUlEQVR4nGOQBgKGHCBg2AgEDMeAgIFIMQCJVhfp3uzUnAAAAABJRU5ErkJggg==";
const BITS: &str =
    "iVBORw0KGgoAAAANSUhEUgAAABAAAAAMAQAAAABDnAAsAAAAEUlEQVR4nGMMZWAJZWDESwIATAgEG3jA5+sAAAAASUVORK5CYII=";
const GRAY_ALPHA: &str =
    "iVBORw0KGgoAAAANSUhEUgAAABAAAAAMCAQAAADB7vUKAAAAGElEQVR4nGNkYBDAC1kYRBjwglEF1FIAADD+AfqTDaQnAAAAAElFTkSuQmCC";

fn decoded(png: &str) -> Vec<((u8, u8), [u8; 4])> {
    let image = decode_png(&crate::integration::decode_base64(png).unwrap()).unwrap();
    assert_eq!((image.width, image.height), (16, 12));
    (0..12)
        .flat_map(|y| (0..16).map(move |x| (x, y)))
        .zip(image.pixels)
        .collect()
}

#[test]
fn every_kind_of_png_pixel_is_read() {
    for ((x, y), pixel) in decoded(RGB) {
        assert_eq!(pixel, [x * 16, y * 20, x * y, 255], "RGB {x},{y}");
    }
    for ((x, y), pixel) in decoded(RGBA16) {
        assert_eq!(pixel, [x * 16, y * 20, 7, 255 - x], "RGBA16 {x},{y}");
    }
    let colors = [
        [255, 0, 0, 255],
        [0, 255, 0, 128],
        [0, 0, 255, 0],
        [9, 8, 7, 255],
    ];
    for ((x, y), pixel) in decoded(PALETTE) {
        assert_eq!(pixel, colors[usize::from((x + y) % 4)], "palette {x},{y}");
    }
    for ((x, y), pixel) in decoded(BITS) {
        let gray = ((x ^ y) & 1) * 255;
        assert_eq!(pixel, [gray, gray, gray, 255], "one bit {x},{y}");
    }
    for ((x, y), pixel) in decoded(GRAY_ALPHA) {
        assert_eq!(pixel, [x * 16, x * 16, x * 16, y * 20], "alpha {x},{y}");
    }
}

/// Whatever arrives, the client must survive it.
#[test]
fn a_damaged_png_is_refused() {
    for png in [RGB, RGBA16, PALETTE, BITS, GRAY_ALPHA] {
        let png = crate::integration::decode_base64(png).unwrap();
        for length in 0..png.len() {
            let _ = decode_png(&png[..length]);
        }
        for index in 0..png.len() {
            for value in [0, 1, 0x7f, 0xff] {
                let mut damaged = png.clone();
                damaged[index] = value;
                let _ = decode_png(&damaged);
            }
        }
        let mut interlaced = png.clone();
        interlaced[28] = 1;
        assert!(decode_png(&interlaced).is_none());
        let mut huge = png;
        huge[16..24].fill(0xff);
        assert!(decode_png(&huge).is_none());
    }
}

#[test]
fn damaged_uploads_are_ignored() {
    let mut host = host();
    host.apply(&upload(9, 100, (8, 8), b"not a PNG image, at all"));
    host.apply(&upload(10, 32, (8, 8), &[0; 12]));
    host.apply(b"\x1b_Ga=t,f=24,s=1,v=1,i=11,q=2,m=0;***\x1b\\");
    for id in 9..=11 {
        host.apply(&display(id, 1, AREA, ""));
    }
    assert_eq!(flushed(&mut host), "");
}

/// A photo has far more colors than Sixel can name.
#[test]
fn many_colors_are_reduced_to_close_ones() {
    let pixels: Vec<[u8; 4]> = (0..64 * 64)
        .map(|index| {
            let (x, y) = (index % 64, index / 64);
            [(x * 4) as u8, (y * 4) as u8, ((x + y) * 2) as u8, 255]
        })
        .collect();
    let (palette, reduced) = reduce_colors(&pixels);
    assert!(palette.len() > 200 && palette.len() <= MAX_COLORS);
    let error: u64 = pixels
        .iter()
        .zip(&reduced)
        .map(|(pixel, color)| {
            let color = palette[usize::from(*color)];
            let differences = pixel.iter().zip(color).map(|(a, b)| a.abs_diff(b));
            differences.map(u64::from).sum::<u64>()
        })
        .sum();
    let mean = error as f64 / (pixels.len() * 3) as f64;
    assert!(mean < 6.0, "mean error {mean}");
}
