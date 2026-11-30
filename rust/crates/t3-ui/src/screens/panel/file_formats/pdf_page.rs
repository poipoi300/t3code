//! What a PDF preview's helper answers with, on every platform with helpers: the rasterizer
//! itself (`pdf`) is built only where one can run.

pub(super) struct PageImage {
    pub png: Vec<u8>,
}

#[derive(Clone, Copy, Debug, thiserror::Error, PartialEq, Eq)]
pub(super) enum PdfError {
    #[error("Unable to open PDF.")]
    Damaged = 1,
    #[error("This PDF is password protected.")]
    Encrypted = 2,
    #[error("Preview limited to 2,000 pages. Save this PDF to read it in full.")]
    TooManyPages = 3,
    #[error("This PDF page could not render.")]
    Page = 4,
    /// The helper's memory limit is not in force, so it draws none.
    #[error("PDFs can't be previewed here.")]
    NoMemoryLimit = 5,
}

impl PdfError {
    pub(super) fn from_code(code: u8) -> Option<Self> {
        [
            Self::Damaged,
            Self::Encrypted,
            Self::TooManyPages,
            Self::Page,
            Self::NoMemoryLimit,
        ]
        .into_iter()
        .find(|error| *error as u8 == code)
    }
}
