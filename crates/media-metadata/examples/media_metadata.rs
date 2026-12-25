//! Prints the length and size of a video or audio file, and saves a preview of a video as a PPM image.
//!
//! Usage: `cargo run --example media_metadata -- <file> [preview.ppm]`

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let path = args.next().ok_or("pass the path of a video or audio file")?;
    let file = robius_media_metadata::MediaFile::open(path)?;
    println!("length: {:?}", file.duration());
    println!("size:   {:?}", file.video_size());
    if let (Some(_), Some(preview_path)) = (file.video_size(), args.next()) {
        let preview = file.preview((800, 600))?;
        let mut image = format!("P6 {} {} 255\n", preview.width, preview.height).into_bytes();
        image.extend(preview.rgba.chunks_exact(4).flat_map(|pixel| &pixel[..3]));
        std::fs::write(preview_path, image)?;
    }
    Ok(())
}
