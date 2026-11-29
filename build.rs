//! Draws the app icon (a microphone with a sync badge on an indigo tile),
//! writes it as a multi-size `.ico`, and embeds it as icon resource 1. That
//! gives the exe its Explorer icon, and GPUI loads resource 1 for the setup
//! window. The tray icon is separate: `tray::draw_icon` shows the link state.
use std::{env, fs, path::PathBuf};

const SIZES: [u32; 8] = [16, 20, 24, 32, 40, 48, 64, 256];
/// Samples per pixel along each axis.
const SUPERSAMPLE: u32 = 4;

type Rgba = [f32; 4];

const WHITE: Rgba = [1., 1., 1., 1.];
const TILE_TOP: [f32; 3] = [0.40, 0.45, 0.96];
const TILE_BOTTOM: [f32; 3] = [0.27, 0.30, 0.80];
const BADGE: Rgba = [0.17, 0.70, 0.43, 1.];

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let out = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let ico = out.join("app.ico");
    fs::write(&ico, encode_ico(&SIZES)).expect("write app.ico");
    let rc = out.join("app.rc");
    let ico_path = ico.display().to_string().replace('\\', "/");
    fs::write(&rc, resource_script(&ico_path)).expect("write app.rc");
    embed_resource::compile(&rc, embed_resource::NONE)
        .manifest_optional()
        .expect("compile the icon resource");
}

/// The icon plus version info, so Explorer's Properties > Details shows the
/// version from `Cargo.toml`.
fn resource_script(ico_path: &str) -> String {
    println!("cargo:rerun-if-env-changed=CARGO_PKG_VERSION");
    let version = env::var("CARGO_PKG_VERSION").expect("CARGO_PKG_VERSION");
    let mut parts: Vec<u16> = version
        .split(['-', '+'])
        .next()
        .unwrap_or_default()
        .split('.')
        .map(|part| part.parse().unwrap_or(0))
        .collect();
    parts.resize(4, 0);
    let numeric = parts
        .iter()
        .map(u16::to_string)
        .collect::<Vec<_>>()
        .join(",");
    format!(
        r#"1 ICON "{ico_path}"

1 VERSIONINFO
FILEVERSION {numeric}
PRODUCTVERSION {numeric}
FILEOS 0x40004
FILETYPE 0x1
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904B0"
    BEGIN
      VALUE "FileDescription", "Discord Mute Sync"
      VALUE "ProductName", "Discord Mute Sync"
      VALUE "OriginalFilename", "discord-mute-sync.exe"
      VALUE "FileVersion", "{version}"
      VALUE "ProductVersion", "{version}"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#
    )
}

// ---------------------------------------------------------------------------
// Shapes, in a unit square with y pointing down
// ---------------------------------------------------------------------------

fn length(x: f32, y: f32) -> f32 {
    (x * x + y * y).sqrt()
}

/// Distance from `p` to the segment `a`-`b`.
fn segment(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    let (abx, aby) = (b.0 - a.0, b.1 - a.1);
    let t = (((p.0 - a.0) * abx + (p.1 - a.1) * aby) / (abx * abx + aby * aby)).clamp(0., 1.);
    length(p.0 - (a.0 + t * abx), p.1 - (a.1 + t * aby))
}

fn rounded_square(p: (f32, f32), inset: f32, radius: f32) -> bool {
    let half = 0.5 - inset - radius;
    let qx = ((p.0 - 0.5).abs() - half).max(0.);
    let qy = ((p.1 - 0.5).abs() - half).max(0.);
    length(qx, qy) <= radius
}

fn triangle(p: (f32, f32), a: (f32, f32), b: (f32, f32), c: (f32, f32)) -> bool {
    let edge = |u: (f32, f32), v: (f32, f32)| (v.0 - u.0) * (p.1 - u.1) - (v.1 - u.1) * (p.0 - u.0);
    let (d1, d2, d3) = (edge(a, b), edge(b, c), edge(c, a));
    let negative = d1 < 0. || d2 < 0. || d3 < 0.;
    let positive = d1 > 0. || d2 > 0. || d3 > 0.;
    !(negative && positive)
}

const MIC_X: f32 = 0.40;
const STROKE: f32 = 0.05;

fn microphone(p: (f32, f32)) -> bool {
    // Capsule.
    if segment(p, (MIC_X, 0.25), (MIC_X, 0.45)) <= 0.115 {
        return true;
    }
    // Holder: the lower half of a ring around the capsule.
    let (cx, cy, r) = (MIC_X, 0.45, 0.19);
    if p.1 >= cy && (length(p.0 - cx, p.1 - cy) - r).abs() <= STROKE / 2. {
        return true;
    }
    // Stem and base.
    segment(p, (MIC_X, cy + r), (MIC_X, 0.78)) <= STROKE / 2.
        || segment(p, (MIC_X - 0.11, 0.79), (MIC_X + 0.11, 0.79)) <= STROKE / 2.
}

const BADGE_C: (f32, f32) = (0.725, 0.725);
const BADGE_R: f32 = 0.215;
const BADGE_GAP: f32 = 0.04;

/// Two arrows chasing each other around a circle.
fn sync_arrows(p: (f32, f32)) -> bool {
    let (cx, cy) = BADGE_C;
    let r = 0.11;
    let stroke = 0.042;
    let (dx, dy) = (p.0 - cx, p.1 - cy);
    let angle = dy.atan2(dx).to_degrees().rem_euclid(360.);
    let on_ring = (length(dx, dy) - r).abs() <= stroke / 2.;
    // Arcs run clockwise on screen (increasing angle with y down); each ends
    // in an arrowhead, leaving a gap before the other arc starts.
    let arcs = [(195_f32, 315_f32), (15_f32, 135_f32)];
    for (start, end) in arcs {
        if on_ring && angle >= start && angle <= end {
            return true;
        }
        let theta = end.to_radians();
        let (nx, ny) = (theta.cos(), theta.sin());
        let (tx, ty) = (-ny, nx);
        let base = (cx + r * nx, cy + r * ny);
        let (w, h) = (0.06, 0.075);
        let tip = (base.0 + tx * h, base.1 + ty * h);
        let outer = (base.0 + nx * w, base.1 + ny * w);
        let inner = (base.0 - nx * w, base.1 - ny * w);
        if triangle(p, tip, outer, inner) {
            return true;
        }
    }
    false
}

fn sample(p: (f32, f32)) -> Rgba {
    if !rounded_square(p, 0.03, 0.22) {
        return [0.; 4];
    }
    let t = p.1.clamp(0., 1.);
    let tile = [
        TILE_TOP[0] + (TILE_BOTTOM[0] - TILE_TOP[0]) * t,
        TILE_TOP[1] + (TILE_BOTTOM[1] - TILE_TOP[1]) * t,
        TILE_TOP[2] + (TILE_BOTTOM[2] - TILE_TOP[2]) * t,
        1.,
    ];
    let badge_distance = length(p.0 - BADGE_C.0, p.1 - BADGE_C.1);
    if badge_distance <= BADGE_R {
        return if sync_arrows(p) { WHITE } else { BADGE };
    }
    if badge_distance > BADGE_R + BADGE_GAP && microphone(p) {
        return WHITE;
    }
    tile
}

/// Renders one size as straight-alpha BGRA rows, top-down.
fn render(size: u32) -> Vec<u8> {
    let mut pixels = Vec::with_capacity((size * size * 4) as usize);
    let samples = (SUPERSAMPLE * SUPERSAMPLE) as f32;
    for y in 0..size {
        for x in 0..size {
            let mut sum = [0_f32; 4];
            for sy in 0..SUPERSAMPLE {
                for sx in 0..SUPERSAMPLE {
                    let px = (x as f32 + (sx as f32 + 0.5) / SUPERSAMPLE as f32) / size as f32;
                    let py = (y as f32 + (sy as f32 + 0.5) / SUPERSAMPLE as f32) / size as f32;
                    let [r, g, b, a] = sample((px, py));
                    sum = [sum[0] + r * a, sum[1] + g * a, sum[2] + b * a, sum[3] + a];
                }
            }
            let alpha = sum[3] / samples;
            let channel = |premultiplied: f32| {
                if sum[3] > 0. {
                    ((premultiplied / sum[3]) * 255.).round() as u8
                } else {
                    0
                }
            };
            pixels.extend_from_slice(&[
                channel(sum[2]),
                channel(sum[1]),
                channel(sum[0]),
                (alpha * 255.).round() as u8,
            ]);
        }
    }
    pixels
}

// ---------------------------------------------------------------------------
// ICO encoding (32-bit DIB entries)
// ---------------------------------------------------------------------------

fn encode_ico(sizes: &[u32]) -> Vec<u8> {
    let images: Vec<Vec<u8>> = sizes.iter().map(|&size| encode_dib(size)).collect();
    let mut ico = Vec::new();
    ico.extend_from_slice(&0_u16.to_le_bytes());
    ico.extend_from_slice(&1_u16.to_le_bytes());
    ico.extend_from_slice(&(sizes.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * sizes.len() as u32;
    for (&size, image) in sizes.iter().zip(&images) {
        let dimension = if size >= 256 { 0 } else { size as u8 };
        ico.extend_from_slice(&[dimension, dimension, 0, 0]);
        ico.extend_from_slice(&1_u16.to_le_bytes());
        ico.extend_from_slice(&32_u16.to_le_bytes());
        ico.extend_from_slice(&(image.len() as u32).to_le_bytes());
        ico.extend_from_slice(&offset.to_le_bytes());
        offset += image.len() as u32;
    }
    for image in images {
        ico.extend_from_slice(&image);
    }
    ico
}

fn encode_dib(size: u32) -> Vec<u8> {
    let pixels = render(size);
    let row = (size * 4) as usize;
    let mask_row = size.div_ceil(32) as usize * 4;
    let mut dib = Vec::new();
    for value in [40_u32, size, size * 2] {
        dib.extend_from_slice(&value.to_le_bytes());
    }
    dib.extend_from_slice(&1_u16.to_le_bytes());
    dib.extend_from_slice(&32_u16.to_le_bytes());
    for value in [
        0_u32,
        (pixels.len() + mask_row * size as usize) as u32,
        0,
        0,
        0,
        0,
    ] {
        dib.extend_from_slice(&value.to_le_bytes());
    }
    // DIB rows are bottom-up.
    for y in (0..size as usize).rev() {
        dib.extend_from_slice(&pixels[y * row..(y + 1) * row]);
    }
    // AND mask: all zero, the alpha channel does the work.
    dib.resize(dib.len() + mask_row * size as usize, 0);
    dib
}
