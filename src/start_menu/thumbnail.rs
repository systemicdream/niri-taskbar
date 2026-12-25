//! Small pictures of what's in files.

use std::path::{Path, PathBuf};

use waybar_cffi::gtk::{
    gdk_pixbuf::{Colorspace, Pixbuf},
    gio::{self, Cancellable, FileQueryInfoFlags},
    glib::Bytes,
    prelude::*,
};

/// The size of the largest image to make a thumbnail of, in bytes.
const MAX_IMAGE: i64 = 32 << 20;

/// The sizes of thumbnail that other applications can have saved, with the smallest first since
/// those are the quickest to load.
const SAVED: [(&str, &str); 4] = [
    ("thumbnail::path-normal", "thumbnail::is-valid-normal"),
    ("thumbnail::path-large", "thumbnail::is-valid-large"),
    ("thumbnail::path-xlarge", "thumbnail::is-valid-xlarge"),
    ("thumbnail::path-xxlarge", "thumbnail::is-valid-xxlarge"),
];

/// The pixels of a thumbnail. Unlike a `Pixbuf`, this can be sent between threads.
pub struct Thumbnail {
    pixels: Bytes,
    alpha: bool,
    bits: i32,
    width: i32,
    height: i32,
    stride: i32,
}

impl Thumbnail {
    /// Loads the thumbnail that another application has saved for a file, or makes one if the file
    /// is an image. This blocks.
    ///
    /// The size is in physical pixels.
    pub fn load(path: &str, size: i32) -> Option<Self> {
        let info = gio::File::for_path(path)
            .query_info(
                "thumbnail::*,standard::size,standard::type",
                FileQueryInfoFlags::NONE,
                Cancellable::NONE,
            )
            .ok()?;
        // Reading from anything else, such as a pipe, might never finish.
        if info.file_type() != gio::FileType::Regular {
            return None;
        }

        saved(&info)
            .and_then(|saved| Self::read(&saved, size))
            .or_else(|| {
                (is_image(path) && info.size() <= MAX_IMAGE)
                    .then(|| Self::read(Path::new(path), size))?
            })
    }

    fn read(path: &Path, size: i32) -> Option<Self> {
        let pixbuf = Pixbuf::from_file_at_scale(path, size, size, true)
            .inspect_err(|e| tracing::debug!(%e, ?path, "cannot load thumbnail"))
            .ok()?;
        // Photos can be stored sideways.
        let pixbuf = pixbuf.apply_embedded_orientation().unwrap_or(pixbuf);
        Some(Self {
            pixels: pixbuf.read_pixel_bytes(),
            alpha: pixbuf.has_alpha(),
            bits: pixbuf.bits_per_sample(),
            width: pixbuf.width(),
            height: pixbuf.height(),
            stride: pixbuf.rowstride(),
        })
    }

    pub fn into_pixbuf(self) -> Pixbuf {
        Pixbuf::from_bytes(
            &self.pixels,
            Colorspace::Rgb,
            self.alpha,
            self.bits,
            self.width,
            self.height,
            self.stride,
        )
    }
}

/// Finds a saved thumbnail that's no older than the file.
fn saved(info: &gio::FileInfo) -> Option<PathBuf> {
    SAVED
        .iter()
        .filter(|(_, valid)| info.boolean(valid))
        .find_map(|(path, _)| info.attribute_byte_string(path))
        .map(|path| PathBuf::from(path.as_str()))
}

/// Guesses whether a file is an image from its name.
fn is_image(path: &str) -> bool {
    gio::content_type_get_mime_type(&super::content_type(path))
        .is_some_and(|mime| mime.starts_with("image/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn makes_thumbnails_of_images_only() {
        let root = std::env::temp_dir().join(format!("niri-taskbar-thumb-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let image = root.join("image.png");
        let other = root.join("image.txt");
        let pixbuf = Pixbuf::new(Colorspace::Rgb, true, 8, 200, 100).unwrap();
        pixbuf.fill(0xff00_00ff);
        pixbuf.savev(&image, "png", &[]).unwrap();
        std::fs::copy(&image, &other).unwrap();

        let load = |path: &Path| Thumbnail::load(path.to_str().unwrap(), 32);
        let thumbnail = load(&image).map(Thumbnail::into_pixbuf);
        let others = [&other, &root].map(|path| load(path).is_some());
        let _ = std::fs::remove_dir_all(&root);

        let thumbnail = thumbnail.unwrap();
        assert_eq!((thumbnail.width(), thumbnail.height()), (32, 16));
        assert_eq!(thumbnail.read_pixel_bytes()[..3], [0xff, 0, 0]);
        assert_eq!(others, [false, false]);
    }

    #[test]
    fn recognises_images() {
        for name in ["/a/b.png", "/a/b.jpg", "/a/b.webp", "/a/b.svg"] {
            assert!(is_image(name), "{name}");
        }
        assert!(!is_image("/a/b.txt"));
        assert!(!is_image("/a/png"));
    }

    /// Run with `cargo test --release -- --ignored --nocapture time_thumbnails`.
    #[test]
    #[ignore = "depends on what's in the home directory"]
    fn time_thumbnails() {
        use super::super::files::{Index, Scope};
        let index = Index::load(&Scope::new(&Default::default()));
        for query in ["png", "jpg", "webp", "svg", "mp4", "mkv", "pdf"] {
            let (_, files) = index.search(query, 40);
            let start = std::time::Instant::now();
            let mut slowest = std::time::Duration::ZERO;
            let mut loaded = 0;
            for file in &files {
                let start = std::time::Instant::now();
                loaded += usize::from(Thumbnail::load(&file.path, 32).is_some());
                slowest = slowest.max(start.elapsed());
            }
            println!(
                "{query}: {loaded} of {} in {:?}, slowest {slowest:?}",
                files.len(),
                start.elapsed()
            );
        }
    }
}
