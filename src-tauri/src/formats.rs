//! Canonical image formats supported end-to-end by folder scanning, Drive
//! uploads, thumbnail generation, and WebView previews.

use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageFormat {
    pub extensions: &'static [&'static str],
    pub content_type: &'static str,
    /// Whether the original bytes can be rendered directly by the app WebView.
    /// Formats without native WebView support still work in the Gallery through
    /// their generated JPEG thumbnails.
    pub webview_renderable: bool,
}

pub const SUPPORTED_IMAGE_FORMATS: &[ImageFormat] = &[
    ImageFormat {
        extensions: &["png"],
        content_type: "image/png",
        webview_renderable: true,
    },
    ImageFormat {
        extensions: &["jpg", "jpeg"],
        content_type: "image/jpeg",
        webview_renderable: true,
    },
    ImageFormat {
        extensions: &["gif"],
        content_type: "image/gif",
        webview_renderable: true,
    },
    ImageFormat {
        extensions: &["webp"],
        content_type: "image/webp",
        webview_renderable: true,
    },
    ImageFormat {
        extensions: &["bmp"],
        content_type: "image/bmp",
        webview_renderable: true,
    },
    ImageFormat {
        extensions: &["tif", "tiff"],
        content_type: "image/tiff",
        webview_renderable: false,
    },
];

/// Default include list, including the leading dot used by configuration.
pub fn default_extensions() -> Vec<String> {
    SUPPORTED_IMAGE_FORMATS
        .iter()
        .flat_map(|format| format.extensions.iter())
        .map(|extension| format!(".{extension}"))
        .collect()
}

/// Human-readable format list for validation errors and UI copy.
pub fn supported_format_labels() -> String {
    SUPPORTED_IMAGE_FORMATS
        .iter()
        .map(|format| {
            format
                .extensions
                .iter()
                .map(|extension| extension.to_ascii_uppercase())
                .collect::<Vec<_>>()
                .join("/")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn format_for_extension(extension: &str) -> Option<&'static ImageFormat> {
    let extension = extension
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase();
    SUPPORTED_IMAGE_FORMATS
        .iter()
        .find(|format| format.extensions.iter().any(|value| *value == extension))
}

pub fn format_for_path(path: &Path) -> Option<&'static ImageFormat> {
    path.extension()
        .and_then(|extension| extension.to_str())
        .and_then(format_for_extension)
}

pub fn is_supported_extension(extension: &str) -> bool {
    format_for_extension(extension).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_extensions_match_supported_formats() {
        let extensions = default_extensions();
        assert_eq!(
            extensions,
            vec![
                ".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp", ".tif", ".tiff"
            ]
        );
        assert!(!is_supported_extension(".heic"));
        assert!(!is_supported_extension("heif"));
        assert!(is_supported_extension("PNG"));
        assert_eq!(
            format_for_extension(".tiff").map(|format| format.content_type),
            Some("image/tiff")
        );
        assert_eq!(
            format_for_path(Path::new("shot.HEIC")),
            None,
            "HEIC is not decodable by the thumbnail pipeline or WebView"
        );
    }
}
