//! Bounded reads of signed preview assets, shared by all client hosts.

use base64::{Engine, engine::general_purpose::STANDARD};
use futures::{
    FutureExt,
    future::{LocalBoxFuture, ready},
};
use t3_contracts::assets::AssetResource;

use super::{ProjectFiles, preview::BinaryKind};
use crate::{
    platform::{Credentials, HttpRequest, Platform, PlatformError},
    services::assets::blocked_asset_url,
    types::EnvironmentId,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum AssetReadError {
    #[error("the preview asset is unavailable")]
    Unavailable,
    #[error("the preview asset exceeds the byte limit")]
    TooLarge,
}

impl<P: Platform + Clone + 'static> ProjectFiles<P> {
    /// Mint a fresh URL and read the file under the host HTTP adapter's streaming limit.
    pub fn asset_bytes(
        &self,
        environment: &EnvironmentId,
        resource: AssetResource,
        limit: usize,
        revision: Option<String>,
    ) -> LocalBoxFuture<'static, Result<Vec<u8>, AssetReadError>> {
        if blocked_asset_url(Some(&resource), &self.read_access(environment)).is_some() {
            return ready(Err(AssetReadError::Unavailable)).boxed_local();
        }
        let signed = self.asset_url(environment, resource);
        let platform = self.platform.clone();
        async move {
            let url = signed.await.map_err(|_| AssetReadError::Unavailable)?;
            read_signed_asset(&platform, &url, limit, revision.as_deref()).await
        }
        .boxed_local()
    }
}

impl<P: Platform + Clone + 'static> ProjectFiles<P> {
    /// The bytes of the media an action reads ([`crate::preview::media_bytes::media_read`]), at
    /// most `limit`: a host asset through a freshly minted URL (refused without this connection's
    /// read grant), an inline URL decoded here, or one cookieless `GET` of a web address.
    pub fn media_bytes(
        &self,
        read: crate::preview::media_bytes::MediaRead,
        limit: usize,
    ) -> LocalBoxFuture<'static, Result<Vec<u8>, String>> {
        use crate::preview::media_bytes::{
            MediaRead, TOO_LARGE, UNAVAILABLE, data_url_bytes, web_media_bytes,
        };
        match read {
            MediaRead::Asset(asset) => {
                let bytes = self.asset_bytes(&asset.environment, asset.resource, limit, None);
                async move {
                    bytes.await.map_err(|error| {
                        match error {
                            AssetReadError::TooLarge => TOO_LARGE,
                            AssetReadError::Unavailable => UNAVAILABLE,
                        }
                        .to_owned()
                    })
                }
                .boxed_local()
            }
            MediaRead::Inline(src) => {
                ready(data_url_bytes(&src, limit).map_err(str::to_owned)).boxed_local()
            }
            MediaRead::Web(url) => {
                let platform = self.platform.clone();
                async move { web_media_bytes(&platform, &url, limit).await }.boxed_local()
            }
        }
    }
}

async fn read_signed_asset(
    platform: &impl Platform,
    url: &str,
    limit: usize,
    revision: Option<&str>,
) -> Result<Vec<u8>, AssetReadError> {
    let mut url = url::Url::parse(url).map_err(|_| AssetReadError::Unavailable)?;
    if let Some(revision) = revision {
        url.query_pairs_mut()
            .append_pair("workspace-revision", revision);
    }
    let response = platform
        .http(HttpRequest {
            method: "GET".into(),
            url: url.into(),
            headers: Default::default(),
            body: Vec::new(),
            credentials: Credentials::Omit,
            max_response_bytes: limit,
        })
        .await
        .map_err(|error| match error {
            PlatformError::TooLarge => AssetReadError::TooLarge,
            _ => AssetReadError::Unavailable,
        })?;
    if response.status != 200 {
        return Err(AssetReadError::Unavailable);
    }
    if response.body.len() > limit {
        return Err(AssetReadError::TooLarge);
    }
    Ok(response.body)
}

pub fn preview_data_url(mime: &str, bytes: &[u8]) -> String {
    format!("data:{mime};base64,{}", STANDARD.encode(bytes))
}

/// Extended formats mounted for sent files, with the web's MIME normalization.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttachmentPreview {
    Raster,
    Notebook,
    Binary(Option<BinaryKind>),
    Audio,
    Video,
    Font,
    Pdf,
    /// `docx`, `xlsx` or `pptx`.
    Office(&'static str),
    /// A `.mmd` or `.mermaid` source file.
    Mermaid,
    /// CSV or TSV, with its delimiter.
    Table(char),
}

/// filePreview.ts `officePreviewKind` for the Office Open XML formats: by MIME type, or by name
/// when the type says nothing.
fn office_attachment(name: &str, mime: &str, generic: bool) -> Option<&'static str> {
    [
        (
            "docx",
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        ),
        (
            "xlsx",
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        ),
        (
            "pptx",
            "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        ),
    ]
    .into_iter()
    .find(|(kind, office)| {
        mime == *office || (generic && super::preview::office_preview_kind(name) == Some(*kind))
    })
    .map(|(kind, _)| kind)
}

/// delimitedPreview.ts `filePreviewDelimiter`.
fn attachment_delimiter(name: &str, mime: &str, generic: bool) -> Option<char> {
    match mime {
        "text/csv" => Some(','),
        "text/tab-separated-values" => Some('\t'),
        _ if generic => super::preview::file_preview_delimiter(name),
        _ => None,
    }
}

pub fn attachment_preview(name: &str, mime: &str) -> Option<AttachmentPreview> {
    use super::preview::{self, PathKinds};

    let mime = mime
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let generic = preview::is_generic_mime(&mime);
    let kinds = PathKinds::of(name, false);
    let binary = match mime.as_str() {
        "application/zip"
        | "application/x-zip-compressed"
        | "application/java-archive"
        | "application/x-java-archive"
        | "application/x-tar"
        | "application/gzip"
        | "application/x-gzip"
        | "application/x-compressed-tar" => Some(BinaryKind::Archive),
        "application/vnd.sqlite3" | "application/x-sqlite3" | "application/x-sqlite" => {
            Some(BinaryKind::Sqlite)
        }
        _ if generic => preview::binary_preview_kind(name),
        _ => None,
    };
    if let Some(office) = office_attachment(name, &mime, generic) {
        Some(AttachmentPreview::Office(office))
    } else if mime == "application/x-ipynb+json"
        || ((generic || mime == "application/json")
            && preview::office_preview_kind(name) == Some("ipynb"))
    {
        Some(AttachmentPreview::Notebook)
    } else if let Some(binary) = binary {
        Some(AttachmentPreview::Binary(Some(binary)))
    } else if mime == "application/pdf" || (generic && kinds.pdf) {
        Some(AttachmentPreview::Pdf)
    } else if mime == "text/vnd.mermaid" || (generic && kinds.mermaid) {
        Some(AttachmentPreview::Mermaid)
    } else if mime.starts_with("font/")
        || (generic && preview::is_workspace_font_preview_path(name))
        || (mime == "application/vnd.oasis.opendocument.formula-template"
            && name.to_ascii_lowercase().ends_with(".otf"))
    {
        Some(AttachmentPreview::Font)
    } else if mime.starts_with("image/") || (generic && kinds.image) {
        Some(AttachmentPreview::Raster)
    } else if mime.starts_with("video/") && !generic || (generic && kinds.video) {
        Some(AttachmentPreview::Video)
    } else if mime.starts_with("audio/") || (generic && kinds.audio) {
        Some(AttachmentPreview::Audio)
    } else if let Some(delimiter) = attachment_delimiter(name, &mime, generic) {
        Some(AttachmentPreview::Table(delimiter))
    } else if mime == "application/octet-stream"
        && !kinds.document
        && !kinds.pdf
        && kinds.rendered_mode().is_none()
    {
        Some(AttachmentPreview::Binary(None))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{platform::HttpResponse, testing::FakePlatform};
    use futures::executor::block_on;

    #[test]
    fn sent_documents_and_text_files_pick_their_viewer_by_type_then_name() {
        use AttachmentPreview::{Mermaid, Office, Pdf, Table};
        const WORD: &str =
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document";
        for (name, mime, expected) in [
            ("a.pdf", "application/pdf", Some(Pdf)),
            ("upload", "Application/PDF; x=1", Some(Pdf)),
            ("A.PDF", "application/octet-stream", Some(Pdf)),
            ("upload", WORD, Some(Office("docx"))),
            // The type wins over the name.
            ("sheet.xlsx", WORD, Some(Office("docx"))),
            (
                "book.xlsx",
                "application/octet-stream",
                Some(Office("xlsx")),
            ),
            ("deck.pptx", "", Some(Office("pptx"))),
            ("deck.pptx", "image/png", Some(AttachmentPreview::Raster)),
            ("flow.mmd", "text/plain", Some(Mermaid)),
            ("flow", "text/vnd.mermaid", Some(Mermaid)),
            ("a.csv", "text/csv", Some(Table(','))),
            ("upload", "text/tab-separated-values", Some(Table('\t'))),
            ("a.tsv", "", Some(Table('\t'))),
            ("a.csv", "application/json", None),
            // OpenDocument has no viewer.
            ("a.odt", "application/octet-stream", None),
        ] {
            assert_eq!(attachment_preview(name, mime), expected, "{name} {mime:?}");
        }
    }

    #[test]
    fn refused_preview_bodies_never_reach_the_viewer() {
        let platform = FakePlatform::default();
        for status in [401, 403, 404] {
            platform.push_http(Ok(HttpResponse {
                status,
                headers: Default::default(),
                body: b"blocked".to_vec(),
            }));
            assert_eq!(
                block_on(read_signed_asset(
                    &platform,
                    "https://environment.test/asset",
                    10,
                    None
                )),
                Err(AssetReadError::Unavailable)
            );
        }
    }

    #[test]
    fn preview_reads_give_the_host_a_byte_cap_and_omit_credentials() {
        let platform = FakePlatform::default();
        platform.push_http(Ok(HttpResponse {
            status: 200,
            headers: Default::default(),
            body: vec![0; 5],
        }));
        let signed = "https://environment.test/preview?token=signed";
        let result = block_on(read_signed_asset(&platform, signed, 4, Some("a &=é")));
        assert_eq!(result, Err(AssetReadError::TooLarge));
        assert_eq!(
            platform.http_requests(),
            [HttpRequest {
                method: "GET".into(),
                url: format!("{signed}&workspace-revision=a+%26%3D%C3%A9"),
                headers: Default::default(),
                body: Vec::new(),
                credentials: Credentials::Omit,
                max_response_bytes: 4,
            }]
        );
    }
}
