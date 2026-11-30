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
        let query = match query {
            Some(query) => checked_query(&query)?,
            None => None,
        };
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

/// The query parameters an in-app path may carry through a sign-in, with the characters their
/// values may use. Anything else refuses the destination: a parameter such as `next` or
/// `prompt` is read by the page it lands on, and this list is where a new one gets reviewed.
const REDIRECT_QUERY: [(&str, usize); 1] = [("tab", 32)];

/// `query` re-serialised when it holds only allowed parameters, each once; `None` (no query) for
/// an empty one, and `None` for anything else.
fn checked_query(query: &str) -> Option<Option<String>> {
    let pairs: Vec<(String, String)> = url::form_urlencoded::parse(query.as_bytes())
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    if pairs.is_empty() {
        return Some(None);
    }
    let mut seen = Vec::new();
    for (key, value) in &pairs {
        let limit = REDIRECT_QUERY
            .iter()
            .find_map(|(name, limit)| (name == key).then_some(*limit))?;
        let plain = !value.is_empty()
            && value.len() <= limit
            && value
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'));
        if !plain || seen.contains(key) {
            return None;
        }
        seen.push(key.clone());
    }
    let mut out = url::form_urlencoded::Serializer::new(String::new());
    for (key, value) in &pairs {
        out.append_pair(key, value);
    }
    Some(Some(out.finish()))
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

#[cfg(test)]
mod tests {
    use super::*;

    fn list(destinations: &[&str]) -> RedirectAllowlist {
        let mut list = RedirectAllowlist::default();
        for destination in destinations {
            list.allow(destination).unwrap();
        }
        list
    }

    #[test]
    fn a_redirect_keeps_only_the_query_parameters_in_app_paths_use() {
        let list = list(&["/settings/connections", "/settings/*"]);
        for (requested, expected) in [
            ("/settings/connections", Some("/settings/connections")),
            ("/settings/connections?", Some("/settings/connections")),
            (
                "/settings/connections?tab=routes",
                Some("/settings/connections?tab=routes"),
            ),
            (
                "/settings/connections?tab=a-b_9",
                Some("/settings/connections?tab=a-b_9"),
            ),
            ("/settings/x?next=https://evil.test", None),
            ("/settings/x?tab=routes&next=/admin", None),
            ("/settings/x?tab=a&tab=b", None),
            ("/settings/x?tab=", None),
            ("/settings/x?tab=a%20b", None),
            ("/settings/x?tab=https://evil.test", None),
            ("/settings/x?prompt=hello", None),
            ("/settings/x?TAB=routes", None),
            ("/settings/x?tab", None),
        ] {
            assert_eq!(
                list.resolve(Some(requested)).as_deref(),
                expected,
                "{requested}"
            );
        }
    }

    #[test]
    fn dot_segments_are_resolved_and_the_result_is_matched() {
        let exact = list(&["/settings/*"]);
        let root = list(&["/*"]);
        // `..` is not refused outright: the path is resolved first and then has to match.
        assert_eq!(exact.resolve(Some("/settings/%2e%2e/admin")), None);
        assert_eq!(exact.resolve(Some("/settings/../admin")), None);
        assert_eq!(
            root.resolve(Some("/settings/%2e%2e/admin")).as_deref(),
            Some("/admin")
        );
        assert_eq!(
            exact.resolve(Some("/settings/a/../b")).as_deref(),
            Some("/settings/b")
        );
    }
}
