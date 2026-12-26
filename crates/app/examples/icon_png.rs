//! Writes the My Edit icon (the same procedural drawing as the window and
//! `.ico` icons) as PNG files, for Linux packaging (AppImage, hicolor theme).
//!
//! ```text
//! cargo run -p myedit-app --example icon_png -- <out_dir> [size...]
//! ```
//! Writes `<out_dir>/myedit-<size>.png` for each size (default: 16 24 32 48
//! 64 128 256 512).

use std::fs::File;
use std::io::BufWriter;
use std::path::PathBuf;

#[path = "../src/icon.rs"]
mod icon;

fn main() {
    let mut args = std::env::args_os().skip(1);
    let Some(out) = args.next().map(PathBuf::from) else {
        eprintln!("uso: icon_png <carpeta> [tamaño...]");
        std::process::exit(2);
    };
    let mut sizes: Vec<u32> = args.filter_map(|a| a.to_str()?.parse().ok()).collect();
    if sizes.is_empty() {
        sizes = vec![16, 24, 32, 48, 64, 128, 256, 512];
    }
    std::fs::create_dir_all(&out).expect("create output folder");
    for size in sizes {
        let path = out.join(format!("myedit-{size}.png"));
        let w = BufWriter::new(File::create(&path).expect("create png"));
        let mut enc = png::Encoder::new(w, size, size);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().expect("png header");
        writer
            .write_image_data(&icon::render(size))
            .expect("png data");
        println!("{}", path.display());
    }
}
