//! An owned playback URL for bytes already fetched by the client.

#[cfg(not(target_arch = "wasm32"))]
pub struct MediaSource {
    url: String,
    _file: tempfile::NamedTempFile,
}

#[cfg(not(target_arch = "wasm32"))]
impl MediaSource {
    pub fn from_bytes(
        directory: &std::path::Path,
        extension: &str,
        bytes: &[u8],
    ) -> std::io::Result<Self> {
        use std::io::Write;

        let suffix = if !extension.is_empty()
            && extension.len() <= 16
            && extension
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        {
            format!(".{extension}")
        } else {
            String::new()
        };
        let mut file = tempfile::Builder::new()
            .prefix("t3-media-")
            .suffix(&suffix)
            .tempfile_in(directory)?;
        file.write_all(bytes)?;
        let url = url::Url::from_file_path(file.path()).map_err(|()| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "Invalid media file path")
        })?;
        Ok(Self {
            url: url.into(),
            _file: file,
        })
    }

    pub fn url(&self) -> &str {
        &self.url
    }
}

#[cfg(target_arch = "wasm32")]
pub struct MediaSource(String);

#[cfg(target_arch = "wasm32")]
impl MediaSource {
    pub fn from_bytes(mime: &str, bytes: &[u8]) -> Result<Self, wasm_bindgen::JsValue> {
        let array = js_sys::Uint8Array::from(bytes);
        let parts = js_sys::Array::of1(&array);
        let options = web_sys::BlobPropertyBag::new();
        options.set_type(mime);
        let blob = web_sys::Blob::new_with_u8_array_sequence_and_options(&parts, &options)?;
        web_sys::Url::create_object_url_with_blob(&blob).map(Self)
    }

    pub fn url(&self) -> &str {
        &self.0
    }
}

#[cfg(target_arch = "wasm32")]
impl Drop for MediaSource {
    fn drop(&mut self) {
        let _ = web_sys::Url::revoke_object_url(&self.0);
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    #[test]
    fn playback_file_lives_until_the_source_is_released() {
        let directory = tempfile::tempdir().expect("private playback directory");
        let source = MediaSource::from_bytes(directory.path(), "mp4", b"authorized bytes")
            .expect("playback file");
        let path = url::Url::parse(source.url())
            .expect("playback URL")
            .to_file_path()
            .expect("local path");
        assert_eq!(path.extension().and_then(|ext| ext.to_str()), Some("mp4"));
        assert_eq!(
            std::fs::read(&path).expect("staged media"),
            b"authorized bytes"
        );
        drop(source);
        assert!(!path.exists());
    }
}
