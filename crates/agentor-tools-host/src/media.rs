//! Content-addressed originals shared by sessions in one project. Only descriptors are journaled.
use agentor_model::ImageRef;
use base64::{Engine, engine::general_purpose::STANDARD};
use image::{ImageFormat, ImageReader};
use serde::Deserialize;
use std::{
    fs,
    io::{self, Cursor, Write},
    path::{Path, PathBuf},
};

#[derive(Clone)]
pub struct MediaStore(PathBuf);

pub fn image_read(call: &agentor_model::ToolCall) -> bool {
    call.name == "read"
        && call.arguments.len() == 1
        && call
            .arguments
            .get("path")
            .and_then(serde_json::Value::as_str)
            .and_then(|p| image::ImageFormat::from_path(p).ok())
            .is_some_and(|fmt| {
                matches!(
                    fmt,
                    ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::Gif | ImageFormat::WebP
                )
            })
}

/// Hydrate the final context projection, after compaction and before protocol encoding.
pub struct WithImages<'a>(pub &'a dyn agentor_model::ModelProvider, pub MediaStore);
impl agentor_model::ModelProvider for WithImages<'_> {
    fn supports_late_system_messages(&self) -> bool {
        self.0.supports_late_system_messages()
    }

    fn stream(
        &self,
        mut request: agentor_model::ModelRequest,
        cancellation: agentor_model::CancellationToken,
    ) -> agentor_model::ModelStream {
        if self.1.attach(&mut request).is_err() {
            return Box::pin(futures_util::stream::once(async {
                Err(agentor_model::ModelError::MissingImage)
            }));
        }
        self.0.stream(request, cancellation)
    }
}

use agentor_journal::project_local::ensure_directory;

fn invalid() -> io::Error {
    io::Error::other("Invalid image. Expected PNG, JPEG, WebP or GIF.")
}

fn describe(bytes: &[u8]) -> io::Result<ImageRef> {
    let reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let format = reader.format().ok_or_else(invalid)?;
    if !matches!(
        format,
        ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP | ImageFormat::Gif
    ) {
        return Err(invalid());
    }
    let (width, height) = reader.into_dimensions().map_err(|_| invalid())?;
    if width == 0 || height == 0 {
        return Err(invalid());
    }
    Ok(ImageRef {
        render_edge: None,
        digest: blake3::hash(bytes).to_hex().to_string(),
        mime: format.to_mime_type().into(),
        width,
        height,
    })
}

impl MediaStore {
    pub fn attach(&self, request: &mut agentor_model::ModelRequest) -> io::Result<()> {
        for (index, message) in request.messages.iter().enumerate() {
            let refs = message.image_refs();
            if !refs.is_empty() {
                request.images.insert(
                    index,
                    refs.iter()
                        .map(|r| self.url(r))
                        .collect::<io::Result<_>>()?,
                );
            }
        }
        Ok(())
    }
    /// Root must be the canonical workspace root, not the current subdirectory.
    pub fn new(root: &Path) -> Self {
        Self(root.to_owned())
    }
    fn directory(&self) -> io::Result<PathBuf> {
        let mut dir = self.0.clone();
        for part in [".agentor", "local", "media"] {
            dir.push(part);
            ensure_directory(&dir)?;
        }
        Ok(dir)
    }
    /// Import supported images by their signature; other files remain unmodified.
    /// Only a small prefix is read when the file is not an image.
    pub fn import_if_image(&self, path: &Path) -> io::Result<Option<ImageRef>> {
        use std::io::Read;
        let mut file = fs::File::open(path)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::other("Expected a file"));
        }
        let mut prefix = [0u8; 32];
        let count = file.read(&mut prefix)?;
        if matches!(
            image::guess_format(&prefix[..count]),
            Ok(ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::Gif | ImageFormat::WebP)
        ) {
            self.import(path).map(Some)
        } else {
            Ok(None)
        }
    }

    pub fn import(&self, path: &Path) -> io::Result<ImageRef> {
        if !path.is_file() {
            return Err(io::Error::other("Expected an image file"));
        }
        self.store(&fs::read(path)?)
    }
    pub fn store(&self, bytes: &[u8]) -> io::Result<ImageRef> {
        let descriptor = describe(bytes)?;
        let dir = self.directory()?;
        let path = dir.join(&descriptor.digest);
        if !path.try_exists()? {
            let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
            tmp.write_all(bytes)?;
            tmp.as_file().sync_all()?;
            match tmp.persist_noclobber(path) {
                Ok(_) => return Ok(descriptor),
                Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.error),
            }
        }
        self.load(&descriptor)?;
        Ok(descriptor)
    }
    pub fn load(&self, descriptor: &ImageRef) -> io::Result<Vec<u8>> {
        let hash = blake3::Hash::from_hex(&descriptor.digest).map_err(|_| invalid())?;
        let path = self.directory()?.join(hash.to_hex().as_str());
        if !fs::symlink_metadata(&path)?.is_file() {
            return Err(invalid());
        }
        let bytes = fs::read(path)?;
        let mut original = descriptor.clone();
        original.render_edge = None;
        if describe(&bytes)? != original {
            return Err(invalid());
        }
        Ok(bytes)
    }
    /// A bounded PNG preview. The original remains unchanged in the store.
    pub fn preview(&self, descriptor: &ImageRef) -> io::Result<Vec<u8>> {
        let bytes = self.load(descriptor)?;
        let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
        let mut limits = image::Limits::default();
        limits.max_alloc = Some(128 * 1024 * 1024);
        reader.limits(limits);
        let preview = reader
            .decode()
            .map_err(io::Error::other)?
            .thumbnail(640, 640);
        let mut png = Cursor::new(Vec::new());
        preview
            .write_to(&mut png, ImageFormat::Png)
            .map_err(io::Error::other)?;
        Ok(png.into_inner())
    }

    pub fn url(&self, image: &ImageRef) -> io::Result<String> {
        if image.render_edge.is_some() {
            let (w, h) = image.dimensions();
            let scaled = image::load_from_memory(&self.load(image)?)
                .map_err(|_| invalid())?
                .thumbnail_exact(w, h);
            let mut bytes = Cursor::new(Vec::new());
            scaled
                .write_to(&mut bytes, ImageFormat::Png)
                .map_err(io::Error::other)?;
            return Ok(format!(
                "data:image/png;base64,{}",
                STANDARD.encode(bytes.into_inner())
            ));
        }
        Ok(format!(
            "data:{};base64,{}",
            image.mime,
            STANDARD.encode(self.load(image)?)
        ))
    }
    pub fn rgba(&self, width: u32, height: u32, pixels: Vec<u8>) -> io::Result<ImageRef> {
        let image = image::RgbaImage::from_raw(width, height, pixels).ok_or_else(invalid)?;
        self.png(image.into())
    }
    fn png(&self, image: image::DynamicImage) -> io::Result<ImageRef> {
        let mut bytes = Cursor::new(Vec::new());
        image
            .write_to(&mut bytes, ImageFormat::Png)
            .map_err(io::Error::other)?;
        self.store(bytes.get_ref())
    }
    pub fn view(
        &self,
        workspace: &agentor_tools::Workspace,
        args: serde_json::Value,
    ) -> io::Result<serde_json::Value> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct View {
            path: PathBuf,
            crop: Option<[u32; 4]>,
            max_edge: Option<std::num::NonZeroU32>,
        }
        let view: View = serde_json::from_value(args)?;
        let source = self.import(&workspace.resolve_file(&view.path)?)?;
        let output = if view.crop.is_some() || view.max_edge.is_some() {
            let mut img = image::load_from_memory(&self.load(&source)?).map_err(|_| invalid())?;
            if let Some([x, y, w, h]) = view.crop {
                if w == 0
                    || h == 0
                    || x.checked_add(w).is_none_or(|v| v > img.width())
                    || y.checked_add(h).is_none_or(|v| v > img.height())
                {
                    return Err(io::Error::other("Crop outside image bounds"));
                }
                img = img.crop_imm(x, y, w, h);
            }
            if let Some(edge) = view.max_edge.map(|n| n.get())
                && edge < img.width().max(img.height())
            {
                img = img.thumbnail(edge, edge);
            }
            self.png(img)?
        } else {
            source.clone()
        };
        Ok(serde_json::json!({"original":source,"agentor_images":[output]}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn image_projection_preserves_source_and_verifies_integrity()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let workspace = agentor_tools::Workspace::new(dir.path())?;
        let store = MediaStore::new(workspace.root());
        let path = dir.path().join("photo.png");
        image::RgbaImage::new(120, 80).save(&path)?;
        let original = store.import(&path)?;
        let view = store.view(
            &workspace,
            json!({"path":"photo.png","crop":[10,5,60,30],"max_edge":20}),
        )?;
        assert_eq!(view["agentor_images"][0]["width"], 20);
        assert_eq!(view["agentor_images"][0]["height"], 10);
        assert_eq!(fs::read_dir(store.directory()?)?.count(), 2);
        assert_eq!(store.load(&original)?, fs::read(path)?);
        assert!(
            store
                .view(&workspace, json!({"path":"photo.png","crop":[110,0,20,20]}))
                .is_err()
        );
        assert!(
            store
                .view(&workspace, json!({"path":"../photo.png"}))
                .is_err()
        );
        fs::write(store.directory()?.join(&original.digest), b"corrupt")?;
        assert!(store.load(&original).is_err());
        Ok(())
    }
}
