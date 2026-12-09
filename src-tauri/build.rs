use std::{fs, path::Path};

fn main() {
    ensure_icon();
    // Register app commands with the ACL so capabilities in tauri.conf.json can
    // grant them per window (capsule gets a minimal subset). This generates
    // allow-<command> permissions; keep this list in sync with generate_handler!.
    tauri_build::try_build(
        tauri_build::Attributes::new().app_manifest(tauri_build::AppManifest::new().commands(&[
            "hook_status",
            "show_capsule",
            "hide_capsule",
            "show_main",
            "hide_main",
            "set_pinned",
            "fetch_quota",
            "cancel_fetch",
            "launch_flags",
        ])),
    )
    .expect("failed to run tauri-build");
}

/// Generates a simple 32x32 ring icon (BMP-based ICO) if none exists,
/// so the repo builds without checked-in binary assets.
/// Replace it with your own using `npx tauri icon your-icon.png`.
fn ensure_icon() {
    let path = Path::new("icons/icon.ico");
    if path.exists() {
        return;
    }
    fs::create_dir_all("icons").expect("create icons dir");
    const S: u32 = 32;
    let mut px = Vec::with_capacity((S * S * 4) as usize);
    for row in (0..S).rev() {
        // BMP pixel rows are stored bottom-up
        for col in 0..S {
            let (dx, dy) = (col as f32 + 0.5 - 16.0, row as f32 + 0.5 - 16.0);
            let d = (dx * dx + dy * dy).sqrt();
            let bgra: [u8; 4] = if (10.0..=15.0).contains(&d) {
                if dx > 0.0 && dy < 0.0 { [0x55, 0x4a, 0x3a, 0xff] } else { [0x9b, 0xc5, 0x3f, 0xff] }
            } else if d < 4.0 {
                [0x1f, 0x8a, 0xff, 0xff]
            } else {
                [0, 0, 0, 0]
            };
            px.extend_from_slice(&bgra);
        }
    }
    let mask = vec![0u8; (S * 4) as usize]; // 1-bit AND mask, 4 bytes per row; alpha channel is used instead
    let img_len = (40 + px.len() + mask.len()) as u32;

    let mut ico = Vec::new();
    ico.extend_from_slice(&[0, 0, 1, 0, 1, 0]); // ICONDIR: reserved, type=icon, count=1
    ico.extend_from_slice(&[S as u8, S as u8, 0, 0, 1, 0, 32, 0]); // w, h, colors, reserved, planes, bpp
    ico.extend_from_slice(&img_len.to_le_bytes());
    ico.extend_from_slice(&22u32.to_le_bytes()); // image data offset
    ico.extend_from_slice(&40u32.to_le_bytes()); // BITMAPINFOHEADER size
    ico.extend_from_slice(&(S as i32).to_le_bytes());
    ico.extend_from_slice(&((S * 2) as i32).to_le_bytes()); // height includes the AND mask
    ico.extend_from_slice(&1u16.to_le_bytes());
    ico.extend_from_slice(&32u16.to_le_bytes());
    ico.extend_from_slice(&[0u8; 24]); // compression, image size, resolution, palette
    ico.extend(px);
    ico.extend(mask);
    fs::write(path, ico).expect("write icon");
}
