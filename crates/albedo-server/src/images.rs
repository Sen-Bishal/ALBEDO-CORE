//! Smaller copies of the pictures in `public/`, made when first asked for.
//!
//! `/team.jpg?w=640` is `/team.jpg` at most 640 pixels wide. Only the widths
//! `<Image>` offers are made ([`WIDTHS`]), only from files the app itself holds, so
//! the work a visitor can cause is bounded; two copies are made at a time, off the
//! threads that answer requests. A copy is kept on disk and made again when the
//! original changes. Anything that cannot be done gives the original.

use dom_render_compiler::transforms::image::{RESIZED, WIDTHS};
use image::codecs::jpeg::JpegEncoder;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Semaphore;

/// A picture wider or taller than this is served as it is: opening it would cost
/// more memory than one request should.
const LARGEST_SIDE: u32 = 12_000;
/// The most memory opening one picture may take.
const MOST_MEMORY: u64 = 512 * 1024 * 1024;
const JPEG_QUALITY: u8 = 78;

/// Makes and keeps the copies.
#[derive(Debug, Clone)]
pub struct Copies {
    kept_in: PathBuf,
    making: Arc<Semaphore>,
}

impl Copies {
    /// Keep copies in `kept_in`, made when the first one is.
    #[must_use]
    pub fn new(kept_in: PathBuf) -> Self {
        Self {
            kept_in,
            making: Arc::new(Semaphore::new(2)),
        }
    }

    /// `file` at the width `query` asks for, or `None` where the original answers.
    pub async fn of(&self, file: &Path, query: Option<&str>) -> Option<Vec<u8>> {
        let width = wanted(query?)?;
        let extension = file.extension()?.to_str()?.to_ascii_lowercase();
        if !RESIZED.contains(&extension.as_str()) {
            return None;
        }
        let kept = self.kept_in.join(name_of(file, width, &extension)?);
        if let Ok(bytes) = std::fs::read(&kept) {
            return usable(bytes);
        }
        let _turn = self.making.acquire().await.ok()?;
        // Whoever held the turn before may have been making this one.
        if let Ok(bytes) = std::fs::read(&kept) {
            return usable(bytes);
        }
        let file = file.to_path_buf();
        tokio::task::spawn_blocking(move || {
            // An empty file records that the original is the one to serve.
            let bytes = resized(&file, width).unwrap_or_default();
            keep(&kept, &bytes);
            usable(bytes)
        })
        .await
        .ok()?
    }
}

fn usable(bytes: Vec<u8>) -> Option<Vec<u8>> {
    (!bytes.is_empty()).then_some(bytes)
}

/// `w=640` in a query, when it is a width that is made.
fn wanted(query: &str) -> Option<u32> {
    let width = query
        .split('&')
        .find_map(|pair| pair.strip_prefix("w="))?
        .parse()
        .ok()?;
    WIDTHS.contains(&width).then_some(width)
}

/// Named after the original's path, size and time, so a changed original has none.
fn name_of(file: &Path, width: u32, extension: &str) -> Option<String> {
    let about = std::fs::metadata(file).ok()?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (file, about.len(), about.modified().ok()).hash(&mut hasher);
    Some(format!("{:016x}-{width}.{extension}", hasher.finish()))
}

/// Written beside and moved into place, so no reader sees half of one. Not being able
/// to keep it costs making it again.
fn keep(kept: &Path, bytes: &[u8]) {
    let Some(dir) = kept.parent() else { return };
    let part = kept.with_extension("part");
    let written = std::fs::create_dir_all(dir)
        .and_then(|()| std::fs::write(&part, bytes))
        .and_then(|()| std::fs::rename(&part, kept));
    if let Err(err) = written {
        tracing::debug!(target: "albedo.images", %err, "a smaller copy was not kept");
    }
}

/// `file` at `width`, or `None` when it is no wider, cannot be read as a picture, or
/// comes out larger than it went in.
fn resized(file: &Path, width: u32) -> Option<Vec<u8>> {
    let original = std::fs::metadata(file).ok()?.len();
    let mut reader = ImageReader::open(file).ok()?.with_guessed_format().ok()?;
    let format = reader.format()?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(LARGEST_SIDE);
    limits.max_image_height = Some(LARGEST_SIDE);
    limits.max_alloc = Some(MOST_MEMORY);
    reader.limits(limits);

    let mut decoder = reader.into_decoder().ok()?;
    // A phone stores a portrait on its side and says so. The copy carries no such
    // note, so it is turned here.
    let turned = decoder.orientation().ok()?;
    let mut picture = DynamicImage::from_decoder(decoder).ok()?;
    picture.apply_orientation(turned);
    if picture.width() <= width {
        return None;
    }
    let height = u64::from(picture.height()) * u64::from(width) / u64::from(picture.width());
    let small = picture.thumbnail_exact(width, u32::try_from(height).ok()?.max(1));

    let mut out = std::io::Cursor::new(Vec::new());
    match format {
        ImageFormat::Jpeg => small
            .to_rgb8()
            .write_with_encoder(JpegEncoder::new_with_quality(&mut out, JPEG_QUALITY))
            .ok()?,
        ImageFormat::Png => small.write_to(&mut out, ImageFormat::Png).ok()?,
        _ => return None,
    }
    let out = out.into_inner();
    (u64::try_from(out.len()).ok()? < original).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picture(dir: &Path, name: &str, width: u32, height: u32) -> PathBuf {
        let file = dir.join(name);
        let mut noise = 7_u32;
        image::RgbImage::from_fn(width, height, |x, y| {
            noise = noise.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            image::Rgb([(x % 256) as u8, (y % 256) as u8, (noise >> 24) as u8])
        })
        .save(&file)
        .expect("saves");
        file
    }

    #[tokio::test]
    async fn a_copy_is_made_once_and_again_when_the_original_changes() {
        let dir = tempfile::tempdir().expect("dir");
        let file = picture(dir.path(), "a.jpg", 1000, 500);
        let copies = Copies::new(dir.path().join("kept"));
        let small = copies.of(&file, Some("v=2&w=320")).await.expect("a copy");
        let read = image::load_from_memory(&small).expect("a picture");
        assert_eq!((read.width(), read.height()), (320, 160));
        let kept = || {
            std::fs::read_dir(dir.path().join("kept"))
                .expect("kept")
                .count()
        };
        assert_eq!(kept(), 1);
        assert_eq!(copies.of(&file, Some("w=320")).await, Some(small));
        assert_eq!(kept(), 1);

        picture(dir.path(), "a.jpg", 1200, 1200);
        let small = copies.of(&file, Some("w=320")).await.expect("a new copy");
        let read = image::load_from_memory(&small).expect("a picture");
        assert_eq!((read.width(), read.height()), (320, 320));
    }

    #[tokio::test]
    async fn the_original_answers_whatever_has_no_copy() {
        let dir = tempfile::tempdir().expect("dir");
        let copies = Copies::new(dir.path().join("kept"));
        let small = picture(dir.path(), "small.png", 100, 100);
        assert_eq!(copies.of(&small, Some("w=320")).await, None, "no wider");
        let large = picture(dir.path(), "large.png", 700, 10);
        assert_eq!(copies.of(&large, Some("w=321")).await, None, "not a width");
        assert_eq!(copies.of(&large, None).await, None);
        assert!(copies.of(&large, Some("w=320")).await.is_some());
        let not_one = dir.path().join("b.jpg");
        std::fs::write(&not_one, "text").expect("writes");
        assert_eq!(copies.of(&not_one, Some("w=320")).await, None);
        let vectors = dir.path().join("c.svg");
        std::fs::write(&vectors, "<svg/>").expect("writes");
        assert_eq!(copies.of(&vectors, Some("w=320")).await, None);
    }

    /// Two visitors asking at once get one copy between them.
    #[tokio::test(flavor = "multi_thread")]
    async fn asking_together_makes_one() {
        let dir = tempfile::tempdir().expect("dir");
        let file = picture(dir.path(), "a.jpg", 1500, 900);
        let copies = Copies::new(dir.path().join("kept"));
        let asked = (0..8).map(|_| copies.of(&file, Some("w=640")));
        let answers = futures_util::future::join_all(asked).await;
        assert!(answers
            .iter()
            .all(|answer| answer == &answers[0] && answer.is_some()));
    }
}
