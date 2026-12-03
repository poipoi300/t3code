//! The PDF page types the viewer uses everywhere, and what a helper answers with where one can
//! run: the rasterizer itself (`pdf`) is built only on the desktops.

/// The most text a page answers for find, in UTF-16 units as TS counts it: one past a whole
/// search (TS `MAX_FIND_TEXT`), so a page that fills it shows the search is over the limit.
#[cfg(not(target_arch = "wasm32"))]
pub(super) const MAX_PAGE_TEXT: usize =
    t3_client::workspace::project_files::pdf_layout::MAX_FIND_TEXT + 1;
/// [`MAX_PAGE_TEXT`] in UTF-8 bytes: at most three per UTF-16 unit.
#[cfg(not(target_arch = "wasm32"))]
pub(super) const MAX_PAGE_TEXT_BYTES: usize = 3 * MAX_PAGE_TEXT;

/// The longest side of a page over its shortest that the viewer lays out: a thinner page is too
/// thin to draw (`pdf::page_scale`) and would only stretch the layout.
#[cfg(not(target_arch = "wasm32"))]
const MAX_PAGE_SHAPE: f32 = 4096.0;

/// A page's size in points, as it is drawn (TS: its viewport at scale 1).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct PageSize {
    pub width: f32,
    pub height: f32,
}

impl PageSize {
    /// The size if a page can have it: finite, positive and not thinner than
    /// [`MAX_PAGE_SHAPE`] to one.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn checked(width: f32, height: f32) -> Option<Self> {
        (width.is_finite()
            && height.is_finite()
            && width > 0.0
            && height > 0.0
            && width.max(height) / width.min(height) <= MAX_PAGE_SHAPE)
            .then_some(Self { width, height })
    }

    /// TS: a page's `height / width`.
    pub(super) fn ratio(self) -> f64 {
        f64::from(self.height) / f64::from(self.width)
    }
}

pub(super) struct PageImage {
    pub size: PageSize,
    pub png: Vec<u8>,
}

/// A page's text for find, with its size (TS: find measures each page it reads).
pub(super) struct PageWords {
    pub size: PageSize,
    pub text: String,
}

#[cfg(not(target_arch = "wasm32"))]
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

#[cfg(not(target_arch = "wasm32"))]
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
