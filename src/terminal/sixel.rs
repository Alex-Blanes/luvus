//! Draws the server's images on Windows Terminal (this fork).
//!
//! Windows Terminal does not know the Kitty commands that `kitty_graphics`
//! writes for each client, but it draws Sixel. This client translates exactly
//! those commands, so the server and the protocol stay as they are.
//!
//! A Sixel image is part of the cells under it: text printed there erases that
//! part, and nothing else removes it. So this remembers what every cell shows,
//! prints those cells again when an image goes away, and draws an image again
//! when some of its cells were printed over.
#![cfg_attr(not(windows), allow(dead_code))]

use std::io::{self, Write};
use std::sync::{Arc, Mutex, OnceLock};

use ratatui::backend::{Backend, CrosstermBackend};
use ratatui::buffer::Cell;
use ratatui::layout::Rect;
use unicode_width::UnicodeWidthStr;

/// Windows Terminal draws Sixel as if a cell were this many pixels, whatever
/// the font, and scales the result.
pub(crate) const CELL_PIXELS: (u16, u16) = (10, 20);
/// A palette index is a byte, and this one means "no pixel".
const TRANSPARENT: u8 = u8::MAX;
const MAX_COLORS: usize = TRANSPARENT as usize;
/// Encoded sizes kept, so scrolling an image does not encode it every time.
const MAX_ENCODED: usize = 32;

static HOST: Mutex<Option<Host>> = Mutex::new(None);

/// Whether this client's terminal is Windows Terminal. It has drawn Sixel
/// since 1.22; older versions leave the image's cells empty.
pub(crate) fn active() -> bool {
    static ACTIVE: OnceLock<bool> = OnceLock::new();
    *ACTIVE.get_or_init(|| {
        cfg!(windows) && is_windows_terminal(|name| std::env::var_os(name).is_some())
    })
}

/// Another terminal started from Windows Terminal inherits `WT_SESSION`, but
/// also sets `TERM_PROGRAM`. A client nested in a pane does not reach the host.
fn is_windows_terminal(is_set: impl Fn(&str) -> bool) -> bool {
    is_set("WT_SESSION") && !is_set("TERM_PROGRAM") && !is_set("LUVUS_ENV")
}

fn with_host<T>(run: impl FnOnce(&mut Host) -> T) -> T {
    let mut host = HOST.lock().unwrap_or_else(|error| error.into_inner());
    run(host.get_or_insert_with(Host::default))
}

/// Note the cells a frame is about to print. `clear` means that the frame
/// clears the screen first, after which the server sends its images again.
pub(crate) fn painted(cells: &[(u16, u16, Cell)], clear: bool, size: (u16, u16)) {
    with_host(|host| host.painted(cells, clear, size));
}

/// Take in the Kitty commands of a frame. [`flush`] draws the outcome.
pub(crate) fn apply(graphics: &[u8]) {
    with_host(|host| host.apply(graphics));
}

/// Uncover the cells of removed images, then draw every image that is missing.
pub(crate) fn flush(out: &mut dyn Write) -> io::Result<()> {
    with_host(|host| host.flush(out))
}

#[derive(Default)]
struct Host {
    size: (u16, u16),
    /// What each cell shows. `None` is the second half of a wide character, or
    /// a cell never printed.
    cells: Vec<Option<Cell>>,
    upload: Option<Upload>,
    // A screen holds a handful of each, so plain lists do.
    images: Vec<(u32, Image)>,
    /// By image and placement id, as the server names them.
    placements: Vec<((u32, u32), Placement)>,
    encoded: Vec<(Encoding, Arc<[u8]>)>,
    uncovered: Vec<Rect>,
}

/// What an encoded image depends on: its id, the part shown, and the cells.
type Encoding = (u32, Crop, u16, u16);

struct Upload {
    id: u32,
    format: u32,
    width: u32,
    height: u32,
    data: Vec<u8>,
}

struct Image {
    width: u32,
    height: u32,
    pixels: Vec<[u8; 4]>,
}

/// The part of an image to show, in its own pixels.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Crop {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

struct Placement {
    area: Rect,
    z: i32,
    sixel: Arc<[u8]>,
    drawn: bool,
}

impl Host {
    fn painted(&mut self, cells: &[(u16, u16, Cell)], clear: bool, size: (u16, u16)) {
        if clear || self.size != size {
            *self = Host {
                size,
                cells: vec![None; usize::from(size.0) * usize::from(size.1)],
                ..Host::default()
            };
        }
        for (x, y, cell) in cells {
            if *x >= size.0 || *y >= size.1 {
                continue;
            }
            let index = usize::from(*y) * usize::from(size.0) + usize::from(*x);
            if cell.symbol().width() > 1 && x + 1 < size.0 {
                self.cells[index + 1] = None;
            }
            self.cells[index] = Some(cell.clone());
            for (_, placement) in &mut self.placements {
                if placement.area.contains((*x, *y).into()) {
                    placement.drawn = false;
                }
            }
        }
    }

    fn apply(&mut self, graphics: &[u8]) {
        let mut cursor = (0, 0);
        // Payloads are base64, so every escape starts a new sequence.
        for sequence in graphics.split(|byte| *byte == 0x1b) {
            if let Some(position) = sequence.strip_prefix(b"[") {
                if let Some(position) = cursor_position(position) {
                    cursor = position;
                }
            } else if let Some(body) = sequence.strip_prefix(b"_G") {
                let end = body.iter().position(|byte| *byte == b';');
                let (control, payload) = body.split_at(end.unwrap_or(body.len()));
                if let Ok(control) = std::str::from_utf8(control) {
                    self.command(&Control(control), payload.get(1..).unwrap_or(&[]), cursor);
                }
            }
        }
    }

    fn command(&mut self, control: &Control, payload: &[u8], cursor: (u16, u16)) {
        match control.text("a") {
            Some("p") => self.place(control, cursor),
            Some("d") => self.delete(control),
            action => {
                if action == Some("t") {
                    self.upload = Some(Upload {
                        id: control.number("i"),
                        format: control.number("f"),
                        width: control.number("s"),
                        height: control.number("v"),
                        data: Vec::new(),
                    });
                }
                // A command without an action continues the upload.
                let Some(upload) = self.upload.as_mut() else {
                    return;
                };
                let Some(bytes) = std::str::from_utf8(payload)
                    .ok()
                    .and_then(crate::integration::decode_base64)
                else {
                    self.upload = None;
                    return;
                };
                upload.data.extend(bytes);
                if control.number("m") == 0 {
                    if let Some(upload) = self.upload.take() {
                        let id = upload.id;
                        self.forget(id);
                        if let Some(image) = upload.decode() {
                            self.images.push((id, image));
                        }
                    }
                }
            }
        }
    }

    fn place(&mut self, control: &Control, (x, y): (u16, u16)) {
        let id = control.number("i");
        let Some((_, image)) = self.images.iter().find(|(known, _)| *known == id) else {
            return;
        };
        let area = Rect {
            x,
            y,
            width: control.number("c").try_into().unwrap_or(0),
            height: control.number("r").try_into().unwrap_or(0),
        };
        // An image past the last row would scroll the whole screen.
        if area.is_empty()
            || u32::from(x) + u32::from(area.width) > u32::from(self.size.0)
            || u32::from(y) + u32::from(area.height) > u32::from(self.size.1)
        {
            return;
        }
        let Some(crop) = Crop::of(control, image) else {
            return;
        };
        // shortcut: ignores the X/Y pixel offset inside the first cell, so such
        // an image sits less than one cell off; add it if a program needs it.
        let key = (id, crop, area.width, area.height);
        let sixel = match self.encoded.iter().find(|(known, _)| *known == key) {
            Some((_, sixel)) => Arc::clone(sixel),
            None => {
                let sixel: Arc<[u8]> = encode(image, crop, area.width, area.height).into();
                if self.encoded.len() >= MAX_ENCODED {
                    self.encoded.clear();
                }
                self.encoded.push((key, Arc::clone(&sixel)));
                sixel
            }
        };
        let placement = Placement {
            area,
            z: control.text("z").and_then(|z| z.parse().ok()).unwrap_or(0),
            sixel,
            drawn: false,
        };
        let key = (id, control.number("p"));
        self.remove_placements(|known| *known == key);
        self.placements.push((key, placement));
    }

    fn delete(&mut self, control: &Control) {
        let id = control.number("i");
        let placement = control.text("p").and_then(|p| p.parse::<u32>().ok());
        self.remove_placements(|key| key.0 == id && placement.is_none_or(|p| key.1 == p));
        if control.text("d") == Some("I") {
            self.forget(id);
        }
    }

    /// Drop an image's pixels and everything drawn from them.
    fn forget(&mut self, id: u32) {
        self.remove_placements(|key| key.0 == id);
        self.encoded.retain(|(key, _)| key.0 != id);
        self.images.retain(|(known, _)| *known != id);
    }

    fn remove_placements(&mut self, gone: impl Fn(&(u32, u32)) -> bool) {
        let uncovered = &mut self.uncovered;
        self.placements.retain(|(key, placement)| {
            let gone = gone(key);
            if gone {
                uncovered.push(placement.area);
            }
            !gone
        });
    }

    fn flush(&mut self, out: &mut dyn Write) -> io::Result<()> {
        if self.uncovered.is_empty() && self.placements.iter().all(|(_, image)| image.drawn) {
            return Ok(());
        }
        out.write_all(b"\x1b7")?;
        for area in std::mem::take(&mut self.uncovered) {
            let cells = area.positions().filter_map(|position| {
                let index =
                    usize::from(position.y) * usize::from(self.size.0) + usize::from(position.x);
                let cell = self.cells.get(index)?.as_ref()?;
                Some((position.x, position.y, cell))
            });
            CrosstermBackend::new(&mut *out).draw(cells)?;
            for (_, placement) in &mut self.placements {
                placement.drawn &= !placement.area.intersects(area);
            }
        }
        // Lowest first; drawing one covers those above it that it touches.
        while let Some((lowest, (_, placement))) = self
            .placements
            .iter_mut()
            .enumerate()
            .filter(|(_, (_, placement))| !placement.drawn)
            .min_by_key(|(_, (_, placement))| placement.z)
        {
            let (area, z) = (placement.area, placement.z);
            write!(out, "\x1b[{};{}H", area.y + 1, area.x + 1)?;
            out.write_all(&placement.sixel)?;
            placement.drawn = true;
            for (index, (_, above)) in self.placements.iter_mut().enumerate() {
                if (above.z, index) > (z, lowest) {
                    above.drawn &= !above.area.intersects(area);
                }
            }
        }
        out.write_all(b"\x1b8")
    }
}

/// The `key=value` list of a Kitty command.
struct Control<'a>(&'a str);

impl Control<'_> {
    fn text(&self, name: &str) -> Option<&str> {
        self.0
            .split(',')
            .filter_map(|field| field.split_once('='))
            .find(|(key, _)| *key == name)
            .map(|(_, value)| value)
    }

    fn number(&self, name: &str) -> u32 {
        self.text(name)
            .and_then(|value| value.parse().ok())
            .unwrap_or(0)
    }
}

/// `row;columnH` as zero-based column and row.
fn cursor_position(sequence: &[u8]) -> Option<(u16, u16)> {
    let (row, column) = std::str::from_utf8(sequence.strip_suffix(b"H")?)
        .ok()?
        .split_once(';')?;
    let zero_based = |value: &str| value.parse::<u16>().ok()?.checked_sub(1);
    Some((zero_based(column)?, zero_based(row)?))
}

impl Crop {
    /// A missing size means the rest of the image.
    fn of(control: &Control, image: &Image) -> Option<Self> {
        let (x, y) = (control.number("x"), control.number("y"));
        let rest = (
            image.width.checked_sub(x).filter(|rest| *rest > 0)?,
            image.height.checked_sub(y).filter(|rest| *rest > 0)?,
        );
        let size = |name, rest: u32| match control.number(name) {
            0 => rest,
            size => size.min(rest),
        };
        Some(Self {
            x,
            y,
            width: size("w", rest.0),
            height: size("h", rest.1),
        })
    }
}

impl Upload {
    fn decode(self) -> Option<Image> {
        let (width, height, channels) = match self.format {
            100 => return decode_png(&self.data),
            24 => (self.width, self.height, 3),
            32 => (self.width, self.height, 4),
            _ => return None,
        };
        let pixels = self
            .data
            .chunks_exact(channels)
            .map(|pixel| match *pixel {
                [red, green, blue] => [red, green, blue, 255],
                [red, green, blue, alpha] => [red, green, blue, alpha],
                _ => [0; 4],
            })
            .collect::<Vec<_>>();
        let expected = u64::from(width) * u64::from(height);
        (expected > 0 && pixels.len() as u64 == expected).then_some(Image {
            width,
            height,
            pixels,
        })
    }
}

/// Far more than the server accepts, and small enough to allocate.
const MAX_PNG_SIDE: u32 = 1 << 14;
const MAX_PNG_BYTES: usize = 1 << 27;

/// The server has checked the file already, checksums included, so this only
/// reads it and refuses what it cannot follow.
///
/// shortcut: an interlaced PNG is not drawn, and only a palette can carry a
/// transparent color; add those if a program sends them.
fn decode_png(data: &[u8]) -> Option<Image> {
    let mut rest = data.strip_prefix(b"\x89PNG\r\n\x1a\n")?;
    let (mut header, mut palette, mut alphas) = (&[][..], &[][..], &[][..]);
    let mut packed = Vec::new();
    while let Some((length, tail)) = rest.split_first_chunk::<4>() {
        let (kind, tail) = tail.split_first_chunk::<4>()?;
        let (body, tail) = tail.split_at_checked(u32::from_be_bytes(*length) as usize)?;
        match kind {
            b"IHDR" => header = body,
            b"PLTE" => palette = body,
            b"tRNS" => alphas = body,
            b"IDAT" => packed.extend_from_slice(body),
            _ => {}
        }
        rest = tail.get(4..)?;
    }
    let (width, header) = header.split_first_chunk::<4>()?;
    let (height, header) = header.split_first_chunk::<4>()?;
    let (width, height) = (u32::from_be_bytes(*width), u32::from_be_bytes(*height));
    let &[depth @ (1 | 2 | 4 | 8 | 16), color, 0, 0, 0] = header else {
        return None;
    };
    let channels = match color {
        0 | 3 => 1,
        4 if depth >= 8 => 2,
        2 if depth >= 8 => 3,
        6 if depth >= 8 => 4,
        _ => return None,
    };
    if width == 0 || height == 0 || width.max(height) > MAX_PNG_SIDE {
        return None;
    }
    let (columns, depth) = (width as usize, usize::from(depth));
    let stride = (columns * channels * depth).div_ceil(8);
    let size = (stride + 1) * height as usize;
    if size > MAX_PNG_BYTES {
        return None;
    }
    let mut rows = miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(&packed, size)
        .ok()
        .filter(|rows| rows.len() == size)?;
    unfilter(&mut rows, stride, (channels * depth / 8).max(1))?;

    let mut pixels = Vec::with_capacity(columns * height as usize);
    for row in rows.chunks_exact(stride + 1).map(|row| &row[1..]) {
        // The top eight bits of a sample, or all of a shorter one.
        let sample = |index: usize| match depth {
            16 => row[index * 2],
            8 => row[index],
            _ => {
                let bit = index * depth;
                row[bit / 8] >> (8 - depth - bit % 8) & ((1 << depth) - 1)
            }
        };
        let gray = |index| match depth {
            1 | 2 | 4 => sample(index) * (255 / ((1 << depth) - 1)),
            _ => sample(index),
        };
        for column in 0..columns {
            let at = column * channels;
            pixels.push(match color {
                0 => [gray(at), gray(at), gray(at), 255],
                2 => [sample(at), sample(at + 1), sample(at + 2), 255],
                3 => {
                    let entry = usize::from(sample(at));
                    let color = palette.get(entry * 3..entry * 3 + 3)?;
                    let alpha = alphas.get(entry).copied().unwrap_or(255);
                    [color[0], color[1], color[2], alpha]
                }
                4 => [sample(at), sample(at), sample(at), sample(at + 1)],
                _ => [sample(at), sample(at + 1), sample(at + 2), sample(at + 3)],
            });
        }
    }
    Some(Image {
        width,
        height,
        pixels,
    })
}

/// Undo each row's filter in place. `back` is how far the same sample of the
/// pixel to the left is.
fn unfilter(rows: &mut [u8], stride: usize, back: usize) -> Option<()> {
    let mut above = vec![0; stride];
    for row in rows.chunks_exact_mut(stride + 1) {
        let (filter, line) = row.split_first_mut()?;
        for index in 0..stride {
            let left = index.checked_sub(back).map_or(0, |index| line[index]);
            let corner = index.checked_sub(back).map_or(0, |index| above[index]);
            let up = above[index];
            let guess = match *filter {
                0 => 0,
                1 => left,
                2 => up,
                3 => ((u16::from(left) + u16::from(up)) / 2) as u8,
                4 => {
                    let [a, b, c] = [left, up, corner].map(i16::from);
                    let (to_left, to_up) = ((b - c).abs(), (a - c).abs());
                    let to_corner = (a + b - 2 * c).abs();
                    if to_left <= to_up && to_left <= to_corner {
                        left
                    } else if to_up <= to_corner {
                        up
                    } else {
                        corner
                    }
                }
                _ => return None,
            };
            line[index] = line[index].wrapping_add(guess);
        }
        above.copy_from_slice(line);
    }
    Some(())
}

fn encode(image: &Image, crop: Crop, columns: u16, rows: u16) -> Vec<u8> {
    let width = usize::from(columns) * usize::from(CELL_PIXELS.0);
    // Whole bands of six, so the last one never reaches the next row of cells.
    let height = usize::from(rows) * usize::from(CELL_PIXELS.1) / 6 * 6;
    let (palette, pixels) = reduce_colors(&scale(image, crop, width, height));
    let mut out = format!("\x1bP0;1;0q\"1;1;{width};{height}").into_bytes();
    let percent = |value: u8| (u32::from(value) * 100 + 127) / 255;
    for (index, [red, green, blue]) in palette.iter().enumerate() {
        let (red, green, blue) = (percent(*red), percent(*green), percent(*blue));
        out.extend(format!("#{index};2;{red};{green};{blue}").into_bytes());
    }
    for (index, band) in pixels.chunks(width * 6).enumerate() {
        if index > 0 {
            out.push(b'-');
        }
        encode_band(&mut out, band, width);
    }
    out.extend_from_slice(b"\x1b\\");
    out
}

/// Six rows of pixels: one line of bit columns for each color they use.
fn encode_band(out: &mut Vec<u8>, band: &[u8], width: usize) {
    let mut lines = vec![0u8; MAX_COLORS * width];
    let mut used = [false; MAX_COLORS];
    for (row, pixels) in band.chunks(width).enumerate() {
        for (column, color) in pixels.iter().enumerate() {
            if *color != TRANSPARENT {
                let color = usize::from(*color);
                used[color] = true;
                lines[color * width + column] |= 1 << row;
            }
        }
    }
    let mut first = true;
    for (color, bits) in lines
        .chunks(width)
        .enumerate()
        .filter(|(color, _)| used[*color])
    {
        if !std::mem::take(&mut first) {
            out.push(b'$');
        }
        out.extend(format!("#{color}").into_bytes());
        for run in bits.chunk_by(|a, b| a == b) {
            let symbol = b'?' + run[0];
            if run.len() > 3 {
                out.extend(format!("!{}", run.len()).into_bytes());
                out.push(symbol);
            } else {
                out.extend(std::iter::repeat_n(symbol, run.len()));
            }
        }
    }
}

/// Fit the crop to a size, averaging the pixels that share a target pixel.
fn scale(image: &Image, crop: Crop, width: usize, height: usize) -> Vec<[u8; 4]> {
    let span = |index: usize, target: usize, start: u32, length: u32| {
        let at = |index: usize| index as u64 * u64::from(length) / target as u64;
        let first = at(index);
        let last = at(index + 1).max(first + 1);
        (start as usize + first as usize)..(start as usize + last as usize)
    };
    let mut out = Vec::with_capacity(width * height);
    for row in 0..height {
        let rows = span(row, height, crop.y, crop.height);
        for column in 0..width {
            let columns = span(column, width, crop.x, crop.width);
            let (mut color, mut alpha, mut count) = ([0u64; 3], 0u64, 0u64);
            for y in rows.clone() {
                let start = y * image.width as usize;
                for pixel in &image.pixels[start + columns.start..start + columns.end] {
                    let weight = u64::from(pixel[3]);
                    for (sum, value) in color.iter_mut().zip(pixel) {
                        *sum += u64::from(*value) * weight;
                    }
                    alpha += weight;
                    count += 1;
                }
            }
            let mean = |sum: u64| (sum / alpha.max(1)) as u8;
            out.push([
                mean(color[0]),
                mean(color[1]),
                mean(color[2]),
                (alpha / count) as u8,
            ]);
        }
    }
    out
}

/// Colors that differ only below this precision count as one.
const COLOR_BITS: u32 = 5;

/// Median cut: split the most spread-out group of colors until there are as
/// many groups as Sixel can name, and use the average of each.
fn reduce_colors(pixels: &[[u8; 4]]) -> (Vec<[u8; 3]>, Vec<u8>) {
    #[derive(Clone, Copy, Default)]
    struct Bin {
        count: u64,
        sum: [u64; 3],
    }
    let bin_of = |pixel: &[u8; 4]| {
        pixel[..3].iter().fold(0usize, |index, value| {
            index << COLOR_BITS | usize::from(value >> (8 - COLOR_BITS))
        })
    };
    let channel =
        |bin: u16, axis: usize| bin >> (COLOR_BITS * (2 - axis as u32)) & ((1 << COLOR_BITS) - 1);
    let visible = |pixel: &[u8; 4]| pixel[3] >= 128;

    let mut bins = vec![Bin::default(); 1 << (3 * COLOR_BITS)];
    for pixel in pixels.iter().filter(|pixel| visible(pixel)) {
        let bin = &mut bins[bin_of(pixel)];
        bin.count += 1;
        for (sum, value) in bin.sum.iter_mut().zip(pixel) {
            *sum += u64::from(*value);
        }
    }
    // A group's axis with the widest range, and how much splitting it helps.
    let spread = |group: &[u16]| {
        let range = |axis| {
            let values = group.iter().map(|bin| channel(*bin, axis));
            values.clone().max().unwrap_or(0) - values.min().unwrap_or(0)
        };
        let axis = (0..3).max_by_key(|axis| range(*axis)).unwrap_or(0);
        let count: u64 = group.iter().map(|bin| bins[usize::from(*bin)].count).sum();
        (u64::from(range(axis)) * count, axis)
    };
    let used = (0..bins.len() as u16)
        .filter(|bin| bins[usize::from(*bin)].count > 0)
        .collect::<Vec<_>>();
    let mut groups = vec![(spread(&used), used)];
    while groups.len() < MAX_COLORS {
        let widest = (0..groups.len()).max_by_key(|index| groups[*index].0 .0);
        let Some(index) = widest.filter(|index| groups[*index].0 .0 > 0) else {
            break;
        };
        let ((_, axis), group) = groups.swap_remove(index);
        let mut counts = [0; 1 << COLOR_BITS];
        for bin in &group {
            counts[usize::from(channel(*bin, axis))] += bins[usize::from(*bin)].count;
        }
        // Up to the value that reaches half of the pixels, but never all of them.
        let highest = group
            .iter()
            .map(|bin| channel(*bin, axis))
            .max()
            .unwrap_or(0);
        let (total, mut before, mut limit) = (counts.iter().sum::<u64>(), 0, 0);
        while limit + 1 < highest {
            before += counts[usize::from(limit)];
            if before * 2 >= total {
                break;
            }
            limit += 1;
        }
        let (group, rest): (Vec<u16>, Vec<u16>) =
            group.iter().partition(|bin| channel(**bin, axis) <= limit);
        groups.push((spread(&group), group));
        groups.push((spread(&rest), rest));
    }

    let mut palette = Vec::new();
    let mut color_of = vec![TRANSPARENT; bins.len()];
    for (_, group) in groups.iter().filter(|(_, group)| !group.is_empty()) {
        let (mut count, mut sum) = (0, [0; 3]);
        for bin in group {
            color_of[usize::from(*bin)] = palette.len() as u8;
            count += bins[usize::from(*bin)].count;
            for (total, value) in sum.iter_mut().zip(bins[usize::from(*bin)].sum) {
                *total += value;
            }
        }
        palette.push(sum.map(|total| (total / count) as u8));
    }
    let pixels = pixels
        .iter()
        .map(|pixel| match visible(pixel) {
            true => color_of[bin_of(pixel)],
            false => TRANSPARENT,
        })
        .collect();
    (palette, pixels)
}

#[cfg(test)]
mod tests;
