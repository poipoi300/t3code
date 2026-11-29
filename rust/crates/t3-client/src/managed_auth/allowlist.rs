//! The two allowlists a sign-in is checked against: where the provider may return to, and where
//! the finished sign-in may send the user inside the app.
use super::ConfigError;
use url::Url;

#[derive(Clone, PartialEq, Eq)]
struct ReturnPattern {
    scheme: String,
    host: String,
    /// `None` is any port, which only a loopback host may have; `Some(None)` is no port at all
    /// (an app scheme), and `Some(Some(port))` one port, the scheme's default included.
    port: Option<Option<u16>>,
    path: String,
}

/// The return addresses a sign-in may come back to: exact scheme, host, port and path.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct ReturnAllowlist {
    patterns: Vec<ReturnPattern>,
}

fn is_loopback(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "[::1]")
}

impl ReturnAllowlist {
    pub(crate) fn allow(&mut self, pattern: &str) -> Result<(), ConfigError> {
        let invalid = || ConfigError::Return(pattern.to_owned());
        let (scheme, rest) = pattern.split_once("://").ok_or_else(invalid)?;
        let (authority, path) = rest
            .find('/')
            .map_or((rest, "/"), |index| rest.split_at(index));
        let (host_text, port_text) = match authority.rfind(':') {
            Some(index) if !authority.ends_with(']') => {
                (&authority[..index], Some(&authority[index + 1..]))
            }
            _ => (authority, None),
        };
        // Parse a stand-in address to normalise the host and refuse userinfo, queries and the
        // like in the same way the matched address is read.
        let probe = Url::parse(&format!("{scheme}://{host_text}{path}")).map_err(|_| invalid())?;
        let host = probe.host_str().ok_or_else(invalid)?.to_owned();
        let host = if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]")
        } else {
            host
        };
        if !probe.username().is_empty()
            || probe.password().is_some()
            || probe.query().is_some()
            || probe.fragment().is_some()
            || probe.path() != path
            || !path.starts_with('/')
            || pattern.contains(['?', '#', '@'])
        {
            return Err(invalid());
        }
        let port = match port_text {
            None => Some(probe.port_or_known_default()),
            Some("*") if is_loopback(&host) => None,
            Some(text) => Some(Some(
                text.parse::<u16>()
                    .ok()
                    .filter(|port| *port != 0)
                    .ok_or_else(invalid)?,
            )),
        };
        let scheme = probe.scheme().to_owned();
        // Plain http only ever returns to the machine itself.
        if scheme == "http" && !is_loopback(&host) && host != "localhost" {
            return Err(invalid());
        }
        if matches!(
            scheme.as_str(),
            "javascript" | "data" | "file" | "blob" | "ftp"
        ) {
            return Err(invalid());
        }
        self.patterns.push(ReturnPattern {
            scheme,
            host,
            port,
            path: path.to_owned(),
        });
        Ok(())
    }

    /// Whether `url` is an allowed return: no userinfo and no fragment, and one of the patterns.
    pub fn allows(&self, url: &Url) -> bool {
        if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
            return false;
        }
        let Some(host) = url.host_str() else {
            return false;
        };
        let host = if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]")
        } else {
            host.to_owned()
        };
        self.patterns.iter().any(|pattern| {
            pattern.scheme == url.scheme()
                && pattern.host == host
                && pattern.path == url.path()
                && match pattern.port {
                    Some(port) => url.port_or_known_default() == port,
                    None => url.port().is_some_and(|port| port != 0),
                }
        })
    }

    pub fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }
}

/// Where a finished sign-in may send the user: in-app paths only.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct RedirectAllowlist {
    /// An exact path, or a prefix ending in `/*` that matches the path itself and anything
    /// below it.
    destinations: Vec<String>,
}

impl RedirectAllowlist {
    pub(crate) fn allow(&mut self, destination: &str) -> Result<(), ConfigError> {
        let bare = destination.strip_suffix("/*").unwrap_or(destination);
        let checked = if bare.is_empty() { "/" } else { bare };
        if in_app_path(checked).is_none_or(|(path, _)| path != checked) {
            return Err(ConfigError::Redirect(destination.to_owned()));
        }
        self.destinations.push(destination.to_owned());
        Ok(())
    }

    /// The default destination: the first one allowed that is a plain path, else the app root.
    pub fn default_destination(&self) -> String {
        self.destinations
            .iter()
            .find(|destination| !destination.ends_with("/*"))
            .cloned()
            .unwrap_or_else(|| "/".to_owned())
    }

    /// The in-app destination to use for `requested`, or `None` when it is not one the list
    /// allows. A missing request is the default. The answer is the normalised path, with its
    /// query, never an absolute address.
    pub fn resolve(&self, requested: Option<&str>) -> Option<String> {
        let Some(requested) = requested else {
            return Some(self.default_destination());
        };
        let (path, query) = in_app_path(requested)?;
        self.destinations
            .iter()
            .any(|allowed| match allowed.strip_suffix("/*") {
                Some("") => true,
                Some(prefix) => path == prefix || path.starts_with(&format!("{prefix}/")),
                None => path == *allowed,
            })
            .then(|| match query {
                Some(query) => format!("{path}?{query}"),
                None => path,
            })
    }
}

/// `raw` as a normalised in-app path and query, or `None` when it could leave the app: it must
/// start with exactly one `/`, hold no backslash, control character, space or encoded slash, and
/// resolve (dot segments included) on the same host as a base address.
fn in_app_path(raw: &str) -> Option<(String, Option<String>)> {
    let mut chars = raw.chars();
    if chars.next() != Some('/') || matches!(chars.next(), Some('/' | '\\')) {
        return None;
    }
    if raw.len() > 512
        || raw
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace() || ch == '\\' || ch == '#')
    {
        return None;
    }
    let lowered = raw.to_ascii_lowercase();
    if ["%2f", "%5c", "%00", "%0a", "%0d", "%09"]
        .iter()
        .any(|bad| lowered.contains(bad))
    {
        return None;
    }
    const BASE: &str = "https://app.invalid";
    let base = Url::parse(BASE).ok()?;
    let resolved = base.join(raw).ok()?;
    if resolved.origin() != base.origin() || !resolved.username().is_empty() {
        return None;
    }
    let path = resolved.path().to_owned();
    if !path.starts_with('/') || path.starts_with("//") {
        return None;
    }
    Some((path, resolved.query().map(str::to_owned)))
}
