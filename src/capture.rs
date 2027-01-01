//! Window captures: still images (.png, .jpg) and videos (.webm VP9 or .mp4
//! H.264, the formats browsers play in place of GIF). Videos are encoded by
//! ffmpeg (FFMPEG overrides the path), fed raw RGBA frames on a pipe.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;

use egui::ColorImage;

fn ensure_dir(path: &Path) {
    if let Some(d) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        let _ = std::fs::create_dir_all(d);
    }
}

fn to_rgba(img: &ColorImage) -> image::RgbaImage {
    let [w, h] = img.resolution();
    image::RgbaImage::from_raw(w as u32, h as u32, img.as_raw().to_vec()).expect("image size")
}

/// Writes .png, or .jpg/.jpeg at quality 90.
pub fn save_image(img: &ColorImage, path: &Path) -> Result<(), String> {
    ensure_dir(path);
    let rgba = to_rgba(img);
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("png") => rgba.save(path).map_err(|e| e.to_string()),
        Some("jpg" | "jpeg") => {
            let rgb = image::DynamicImage::ImageRgba8(rgba).to_rgb8();
            let file = std::fs::File::create(path).map_err(|e| e.to_string())?;
            image::codecs::jpeg::JpegEncoder::new_with_quality(file, 90)
                .encode_image(&rgb)
                .map_err(|e| e.to_string())
        }
        _ => Err(format!("{}: use .png or .jpg", path.display())),
    }
}

/// A video being written. Frames go to ffmpeg from a thread, so a slow
/// encoder never stalls the window.
pub struct Video {
    pub path: PathBuf,
    pub fps: u32,
    size: [usize; 2],
    tx: Option<mpsc::SyncSender<Vec<u8>>>,
    writer: Option<thread::JoinHandle<Result<(), String>>>,
    pub frames: u64,
}

impl Video {
    /// Opens the encoder; the frame size is fixed by the first frame.
    pub fn start(path: &Path, fps: u32, first: &ColorImage) -> Result<Video, String> {
        ensure_dir(path);
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase);
        let codec: &[&str] = match ext.as_deref() {
            Some("webm") => &[
                "-c:v", "libvpx-vp9", "-b:v", "0", "-crf", "34", "-row-mt", "1",
                "-deadline", "realtime", "-cpu-used", "8",
            ],
            Some("mp4") => &["-c:v", "libx264", "-preset", "veryfast", "-crf", "23", "-movflags", "+faststart"],
            _ => return Err(format!("{}: use .webm or .mp4", path.display())),
        };
        let [w, h] = first.resolution();
        let exe = std::env::var("FFMPEG").unwrap_or_else(|_| "ffmpeg".into());
        let mut cmd = Command::new(&exe);
        #[cfg(windows)]
        crate::win::quiet(&mut cmd);
        let mut child: Child = cmd
            .args(["-y", "-loglevel", "error", "-f", "rawvideo", "-pix_fmt", "rgba"])
            .args(["-s", &format!("{w}x{h}"), "-r", &fps.to_string(), "-i", "-"])
            // yuv420p needs even sides.
            .args(["-vf", "pad=ceil(iw/2)*2:ceil(ih/2)*2", "-pix_fmt", "yuv420p"])
            .args(codec)
            .arg(path)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("could not start {exe} (needed for video): {e}"))?;
        let mut stdin = child.stdin.take().expect("ffmpeg stdin");
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(64);
        let writer = thread::spawn(move || {
            for frame in rx {
                if stdin.write_all(&frame).is_err() {
                    break;
                }
            }
            drop(stdin);
            let out = child.wait_with_output().map_err(|e| e.to_string())?;
            if out.status.success() {
                Ok(())
            } else {
                Err(format!("ffmpeg: {}", String::from_utf8_lossy(&out.stderr).trim()))
            }
        });
        let mut v = Video {
            path: path.to_path_buf(),
            fps,
            size: [w, h],
            tx: Some(tx),
            writer: Some(writer),
            frames: 0,
        };
        v.push(first, 1);
        Ok(v)
    }

    /// Appends `count` copies of the frame, scaled to the video's size if
    /// the window was resized.
    pub fn push(&mut self, img: &ColorImage, count: u32) {
        if count == 0 {
            return;
        }
        let bytes: Vec<u8> = if img.resolution() == self.size {
            img.as_raw().to_vec()
        } else {
            let [w, h] = self.size;
            image::imageops::resize(&to_rgba(img), w as u32, h as u32, image::imageops::FilterType::Triangle)
                .into_raw()
        };
        if let Some(tx) = &self.tx {
            for _ in 0..count {
                let _ = tx.send(bytes.clone());
                self.frames += 1;
            }
        }
    }

    pub fn seconds(&self) -> f64 {
        self.frames as f64 / f64::from(self.fps)
    }

    /// Closes the pipe and waits for ffmpeg to finish the file.
    pub fn finish(mut self) -> Result<String, String> {
        self.tx.take();
        let r = self.writer.take().expect("writer").join().map_err(|_| "video writer panicked")?;
        r.map(|()| format!("saved {} frames ({:.1} s) to {}", self.frames, self.seconds(), self.path.display()))
    }
}
