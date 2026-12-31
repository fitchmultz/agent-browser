use super::*;

mod contact_sheet;
mod cursor;
mod encoder;
mod state;

fn encode_png(image: &image::RgbImage) -> Vec<u8> {
    let mut png = std::io::Cursor::new(Vec::new());
    image.write_to(&mut png, image::ImageFormat::Png).unwrap();
    png.into_inner()
}

fn solid_png(width: u32, height: u32, color: [u8; 3]) -> Vec<u8> {
    encode_png(&image::RgbImage::from_pixel(
        width,
        height,
        image::Rgb(color),
    ))
}

fn video_frame(
    sequence: u64,
    image_data: Vec<u8>,
    timestamp: f64,
    device_width: f64,
    device_height: f64,
) -> CapturedVideoFrame {
    CapturedVideoFrame {
        sequence,
        image_data: Arc::new(image_data),
        elapsed: Duration::ZERO,
        captured_at: tokio::time::Instant::now(),
        timestamp,
        device_width,
        device_height,
    }
}
