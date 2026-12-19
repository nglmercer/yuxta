//! `cargo run --release -p yuxta-capture --example grab -- OUTPUT FRAMES OUT.ppm`
//! Captures FRAMES frames of OUTPUT, prints the rate and the copy time, and
//! writes the last frame as a PPM image.

use std::io::Write as _;
use std::time::Instant;

use yuxta_capture::Screencopy;
use yuxta_core::{CaptureBackend, PixelFormat};

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let [_, output, frames, out] = args.as_slice() else {
        anyhow::bail!("usage: grab OUTPUT FRAMES OUT.ppm");
    };
    let frames: u32 = frames.parse()?;
    let mut capture = Screencopy::connect(output)?;
    let mut last = Vec::new();
    let mut size = (0, 0);
    let start = Instant::now();
    let mut waits = Vec::new();
    for _ in 0..frames {
        let t = Instant::now();
        capture.next_frame(&mut |f| {
            waits.push(t.elapsed().as_secs_f64() * 1000.0);
            size = (f.width, f.height);
            last.clear();
            for row in f.data.chunks(f.stride as usize).take(f.height as usize) {
                for px in row[..f.width as usize * 4].as_chunks::<4>().0 {
                    let rgb = match f.format {
                        PixelFormat::Xrgb8888 | PixelFormat::Argb8888 => [px[2], px[1], px[0]],
                        PixelFormat::Xbgr8888 | PixelFormat::Abgr8888 => [px[0], px[1], px[2]],
                    };
                    last.extend_from_slice(&rgb);
                }
            }
            Ok(())
        })?;
    }
    let secs = start.elapsed().as_secs_f64();
    waits.sort_by(f64::total_cmp);
    println!(
        "{frames} frames of {}x{} in {secs:.2} s: {:.1} fps; wait per frame p50 {:.1} ms, max {:.1} ms",
        size.0,
        size.1,
        f64::from(frames) / secs,
        waits[waits.len() / 2],
        waits[waits.len() - 1]
    );
    let mut file = std::fs::File::create(out)?;
    write!(file, "P6\n{} {}\n255\n", size.0, size.1)?;
    file.write_all(&last)?;
    Ok(())
}
