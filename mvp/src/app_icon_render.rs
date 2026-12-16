pub const APP_ICON_SIZES: &[u32] = &[16, 20, 24, 32, 48, 64, 256];

const MARGIN: f32 = 0.04;
const PLATE: f32 = 1.0 - 2.0 * MARGIN;
const RADIUS: f32 = PLATE * 0.28;
const WHITE: [f32; 3] = [255.0; 3];

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct IconPalette {
    pub top: [f32; 3],
    pub middle: [f32; 3],
    pub bottom: [f32; 3],
    pub mark: [f32; 3],
    pub rim: [f32; 3],
}

pub const DEFAULT_ICON_PALETTE: IconPalette = IconPalette {
    top: [38.0, 35.0, 62.0],
    middle: [24.0, 24.0, 38.0],
    bottom: [16.0, 16.0, 26.0],
    mark: [212.0, 245.0, 66.0],
    rim: [168.0, 155.0, 255.0],
};

pub const CLASSIC_BLUE_ICON_PALETTE: IconPalette = IconPalette {
    top: [59.0, 130.0, 246.0],
    middle: [37.0, 99.0, 235.0],
    bottom: [29.0, 78.0, 216.0],
    mark: WHITE,
    rim: [29.0, 78.0, 216.0],
};

fn mix(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    std::array::from_fn(|i| a[i] + (b[i] - a[i]) * t)
}

fn plate_distance(x: f32, y: f32) -> f32 {
    let dx = (x - 0.5).abs() - (PLATE * 0.5 - RADIUS);
    let dy = (y - 0.5).abs() - (PLATE * 0.5 - RADIUS);
    dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - RADIUS
}

// Distance to the nearest point on any of the four strokes in the badge's 16-unit viewBox.
fn quill_distance(x: f32, y: f32) -> f32 {
    let top = (x - x.clamp(1.5, 14.5)).hypot(y - 3.5);
    let barb = (x - x.clamp(4.5, 8.0)).hypot(y - 7.5);
    let stem = (x - 8.0).hypot(y - y.clamp(3.5, 13.5));
    let diagonal_offset = ((x - 8.0 - (y - 7.5)) * 0.5).clamp(0.0, 4.0);
    let diagonal = (x - (8.0 + diagonal_offset)).hypot(y - (7.5 - diagonal_offset));
    top.min(barb).min(stem).min(diagonal)
}

fn sample(x: f32, y: f32, stroke_radius: f32, palette: IconPalette) -> Option<[f32; 3]> {
    let edge = plate_distance(x, y);
    if edge > 0.0 {
        return None;
    }
    let scale = PLATE * 0.68 / 16.0;
    if quill_distance((x - 0.5) / scale + 8.0, (y - 0.5) / scale + 8.0) <= stroke_radius {
        return Some(palette.mark);
    }
    let depth = (y - MARGIN) / PLATE;
    let base = if depth < 0.5 {
        mix(palette.top, palette.middle, 2.0 * depth)
    } else {
        mix(palette.middle, palette.bottom, 2.0 * depth - 1.0)
    };
    // A narrow outer rim surrounds the soft, top-lit inner bevel.
    let rim = (1.0 + edge / 0.012).clamp(0.0, 1.0);
    let bevel = (1.0 - (edge + 0.014).abs() / 0.014).max(0.0);
    let light = 0.22 * bevel * (1.0 - 2.0 * depth).max(0.0);
    Some(mix(mix(base, palette.rim, 0.55 * rim), WHITE, light))
}

pub fn render_rgba(size: u32) -> Vec<u8> {
    render_rgba_with_palette(size, DEFAULT_ICON_PALETTE)
}

pub fn render_rgba_with_palette(size: u32, palette: IconPalette) -> Vec<u8> {
    let mut rgba = Vec::with_capacity(size as usize * size as usize * 4);
    let stroke_radius = if size <= 24 { 1.30 } else { 0.875 };
    let grid = size as f32 * 4.0;
    for y in 0..size {
        for x in 0..size {
            let mut rgb = [0.0; 3];
            let mut covered = 0u8;
            for sy in 0..4 {
                for sx in 0..4 {
                    let u = ((4 * x + sx) as f32 + 0.5) / grid;
                    let v = ((4 * y + sy) as f32 + 0.5) / grid;
                    if let Some(color) = sample(u, v, stroke_radius, palette) {
                        for i in 0..3 {
                            rgb[i] += color[i];
                        }
                        covered += 1;
                    }
                }
            }
            // Straight alpha averages only covered samples for the color channels.
            rgba.extend(rgb.map(|c| (c / f32::from(covered.max(1))).round() as u8));
            rgba.push(((u16::from(covered) * 255 + 8) / 16) as u8);
        }
    }
    rgba
}

pub fn encode_ico_dib(size: u32) -> Vec<u8> {
    encode_ico_dib_with_palette(size, DEFAULT_ICON_PALETTE)
}

pub fn encode_ico_dib_with_palette(size: u32, palette: IconPalette) -> Vec<u8> {
    let pixels = render_rgba_with_palette(size, palette);
    let mask_stride = size.div_ceil(32) as usize * 4;
    let mask_offset = 40 + pixels.len();
    let mut dib = vec![0; mask_offset + mask_stride * size as usize];
    dib[0..4].copy_from_slice(&40u32.to_le_bytes());
    dib[4..8].copy_from_slice(&size.to_le_bytes());
    dib[8..12].copy_from_slice(&(2 * size).to_le_bytes());
    dib[12..14].copy_from_slice(&1u16.to_le_bytes());
    dib[14..16].copy_from_slice(&32u16.to_le_bytes());
    for (row, scanline) in pixels.chunks_exact(4 * size as usize).rev().enumerate() {
        for (x, pixel) in scanline.chunks_exact(4).enumerate() {
            if pixel[3] == 0 {
                dib[mask_offset + row * mask_stride + x / 8] |= 0x80 >> (x % 8);
            } else {
                let offset = 40 + (row * size as usize + x) * 4;
                dib[offset..offset + 4].copy_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]]);
            }
        }
    }
    dib
}

// ICO and RT_GROUP_ICON directory entries have the same first 12 bytes.
pub fn icon_entry_prefix(size: u32, dib_len: usize) -> [u8; 12] {
    let dimension = u8::try_from(size).unwrap_or(0);
    let mut entry = [0; 12];
    entry[0..2].fill(dimension);
    entry[4..6].copy_from_slice(&1u16.to_le_bytes());
    entry[6..8].copy_from_slice(&32u16.to_le_bytes());
    entry[8..12].copy_from_slice(&(dib_len as u32).to_le_bytes());
    entry
}

pub fn encode_ico(sizes: &[u32]) -> Vec<u8> {
    encode_ico_with_palette(sizes, DEFAULT_ICON_PALETTE)
}

pub fn encode_ico_with_palette(sizes: &[u32], palette: IconPalette) -> Vec<u8> {
    let mut ico = vec![0; 6 + 16 * sizes.len()];
    ico[2..4].copy_from_slice(&1u16.to_le_bytes());
    ico[4..6].copy_from_slice(&(sizes.len() as u16).to_le_bytes());
    for (i, &size) in sizes.iter().enumerate() {
        let dib = encode_ico_dib_with_palette(size, palette);
        let entry = 6 + 16 * i;
        let offset = ico.len() as u32;
        ico[entry..entry + 12].copy_from_slice(&icon_entry_prefix(size, dib.len()));
        ico[entry + 12..entry + 16].copy_from_slice(&offset.to_le_bytes());
        ico.extend_from_slice(&dib);
    }
    ico
}
