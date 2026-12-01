//! The path a markdown destination names on a host (`markdownLinks.ts`). The guest page asks for
//! an image by it and the server allows an image by it, so both read it here.

pub fn is_windows_absolute(path: &str) -> bool {
    let b = path.as_bytes();
    path.starts_with("\\\\")
        || (b.len() >= 3
            && b[0].is_ascii_alphabetic()
            && b[1] == b':'
            && matches!(b[2], b'/' | b'\\'))
}

/// `/C:/a` (a file URL's pathname) as `C:/a`.
pub fn strip_slash_drive(path: &str) -> &str {
    if path.starts_with('/') && is_windows_absolute(&path[1..]) {
        &path[1..]
    } else {
        path
    }
}

/// `decodeURIComponent`, leaving the whole value as written when any escape is malformed.
pub fn safe_decode_uri_component(s: &str) -> String {
    let mut bytes = Vec::with_capacity(s.len());
    let mut i = 0;
    let raw = s.as_bytes();
    while i < raw.len() {
        if raw[i] == b'%' {
            if i + 2 >= raw.len() {
                return s.into();
            }
            let hex = |b: u8| (b as char).to_digit(16).map(|v| v as u8);
            let (Some(a), Some(b)) = (hex(raw[i + 1]), hex(raw[i + 2])) else {
                return s.into();
            };
            bytes.push(a * 16 + b);
            i += 3;
        } else {
            bytes.push(raw[i]);
            i += 1;
        }
    }
    String::from_utf8(bytes).unwrap_or_else(|_| s.into())
}

/// A `file:` URL's path (still percent-encoded) and its `#hash`.
pub fn parse_file_url_href(href: &str) -> Option<(String, String)> {
    let url = url::Url::parse(href).ok()?;
    if url.scheme() != "file" {
        return None;
    }
    let host = url
        .host_str()
        .filter(|h| !h.eq_ignore_ascii_case("localhost"))
        .unwrap_or_default();
    let path = if host.is_empty() {
        strip_slash_drive(url.path()).into()
    } else {
        format!("\\\\{host}{}", url.path().replace('/', "\\"))
    };
    Some((
        path,
        url.fragment().map_or_else(String::new, |h| format!("#{h}")),
    ))
}

/// The host path an image source names: `markdownDestinationHostPath` over the source as the
/// chat's image renderer reads it (angle brackets dropped, a drive path with forward slashes).
/// `None` for a `file:` URL that does not parse.
pub fn image_destination_host_path(source: &str) -> Option<String> {
    let source = source.trim();
    let source = source
        .strip_prefix('<')
        .and_then(|inner| inner.strip_suffix('>'))
        .unwrap_or(source);
    let encoded = if source
        .get(..5)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("file:"))
    {
        parse_file_url_href(source)?.0
    } else {
        // The query and hash are not part of the path.
        let path = source.split_once('#').map_or(source, |(path, _)| path);
        path.split_once('?')
            .map_or(path, |(path, _)| path)
            .to_owned()
    };
    let decoded = safe_decode_uri_component(&encoded);
    let path = strip_slash_drive(&decoded);
    let drive = path.as_bytes().get(1) == Some(&b':') && is_windows_absolute(path);
    Some(if drive {
        path.replace('\\', "/")
    } else {
        path.to_owned()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_destination_names_the_decoded_path_without_query_or_hash() {
        for (source, path) in [
            ("/work/shot.png", "/work/shot.png"),
            (" </work/my shot.png> ", "/work/my shot.png"),
            ("/work/my%20shot.png?v=2#top", "/work/my shot.png"),
            ("file:///work/my%20shot.png", "/work/my shot.png"),
            ("FILE://localhost/work/a.png", "/work/a.png"),
            ("/work/100%.png", "/work/100%.png"),
            ("C:\\work\\a.png", "C:/work/a.png"),
            ("file:///C:/work/a.png", "C:/work/a.png"),
            ("C:%5Cwork%5Ca.png", "C:/work/a.png"),
        ] {
            assert_eq!(
                image_destination_host_path(source).as_deref(),
                Some(path),
                "{source}"
            );
        }
        assert_eq!(image_destination_host_path("file://["), None);
    }
}
