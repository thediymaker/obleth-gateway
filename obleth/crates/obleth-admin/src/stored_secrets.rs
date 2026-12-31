//! A stored secret goes only to the server it was entered for.
//!
//! The API never returns upstream keys, header values or tokens, but it used
//! to let an address change while keeping them: whoever held the admin token
//! could point a model at a server of their own and be sent its key with the
//! next request. So a write that sends a stored secret to a server that does
//! not already receive it is refused until the secret is entered again.
//!
//! A server is the scheme, host and port of a URL. The path is free to change,
//! and `http` and `https` differ, since a key moved to `http` is readable on
//! the way.
//!
//! Replicas the Slurm provisioner launches are the exception. They come up on
//! a new node and port each time and the provisioner does not know the
//! model's key, so their endpoints may use it (see [`ModelSecrets::endpoint`]).

use std::collections::BTreeSet;

use obleth_config::{ModelEndpoint, ModelRoute, UpstreamHeaders, UpstreamHeadersWrite};

/// The server a URL points at: `scheme://host:port`. `None` for a blank URL.
/// One that cannot be parsed is its own server, equal to nothing else.
pub fn server_of(url: &str) -> Option<String> {
    let url = url.trim();
    if url.is_empty() {
        return None;
    }
    let parsed = reqwest::Url::parse(url)
        .ok()
        .and_then(|u| Some((u.scheme().to_string(), u.host_str()?.to_string(), u)));
    Some(match parsed {
        Some((scheme, host, u)) => format!(
            "{scheme}://{}:{}",
            host.trim_end_matches('.').to_ascii_lowercase(),
            u.port_or_known_default().unwrap_or(0)
        ),
        None => url.to_string(),
    })
}

/// Whether two URLs point at the same server.
pub(crate) fn same_server(a: &str, b: &str) -> bool {
    server_of(a) == server_of(b)
}

fn has_value(secret: Option<&str>) -> bool {
    secret.is_some_and(|s| !s.is_empty())
}

/// The servers that receive a model's API key: its own address, its scoring
/// address, and the endpoints without a key of their own.
pub fn key_servers<'a>(
    api_base: &str,
    verify_api_base: &str,
    endpoints: impl IntoIterator<Item = (&'a str, bool)>,
) -> BTreeSet<String> {
    let inheriting = endpoints
        .into_iter()
        .filter(|(_, own_key)| !own_key)
        .filter_map(|(base, _)| server_of(base));
    [server_of(api_base), server_of(verify_api_base)]
        .into_iter()
        .flatten()
        .chain(inheriting)
        .collect()
}

/// The stored secrets of one model that a write would keep, and the servers
/// that receive them today.
pub(crate) struct ModelSecrets {
    keeps_key: bool,
    keeps_headers: bool,
    key_servers: BTreeSet<String>,
    header_servers: BTreeSet<String>,
}

impl ModelSecrets {
    /// Everything `model` has stored, as nothing in the write replaces it.
    pub(crate) fn of(model: &ModelRoute, endpoints: &[ModelEndpoint]) -> Self {
        Self {
            keeps_key: has_value(model.api_key.as_deref()),
            keeps_headers: model.upstream_headers.values().any(|v| !v.is_empty()),
            key_servers: key_servers(
                &model.api_base,
                &model.verify_api_base,
                endpoints
                    .iter()
                    .map(|e| (e.api_base.as_str(), e.api_key.is_some())),
            ),
            header_servers: std::iter::once(model.api_base.as_str())
                .chain(endpoints.iter().map(|e| e.api_base.as_str()))
                .filter_map(server_of)
                .collect(),
        }
    }

    /// The same for a write that sends these key and header fields. A key it
    /// carries is no longer a stored one, and an empty key clears it; headers
    /// are kept where the write leaves them out or sends `null` for a value.
    pub(crate) fn kept_by(
        mut self,
        api_key: Option<&str>,
        headers: Option<&UpstreamHeadersWrite>,
    ) -> Self {
        self.keeps_key &= api_key.is_none();
        self.keeps_headers &= headers.is_none_or(|h| h.values().any(Option::is_none));
        self
    }

    /// Whether the write may give the model these addresses.
    pub(crate) fn model(&self, api_base: &str, verify_api_base: &str) -> Result<(), String> {
        for (field, base) in [("api_base", api_base), ("verify_api_base", verify_api_base)] {
            let Some(server) = server_of(base) else {
                continue;
            };
            if self.keeps_key && !self.key_servers.contains(&server) {
                return Err(format!(
                    "{field} points at another server ({server}), and the stored API key is only \
                     sent to the server it was entered for. Enter the API key again"
                ));
            }
            // The scoring address gets the key, not the headers.
            if field == "api_base" && self.keeps_headers && !self.header_servers.contains(&server) {
                return Err(format!(
                    "{field} points at another server ({server}), and stored upstream header \
                     values are only sent to the server they were entered for. Enter the header \
                     values again"
                ));
            }
        }
        Ok(())
    }

    /// Whether the write may give one of the model's endpoints the address
    /// `api_base`. `own_key`: the endpoint has a key of its own, so the
    /// model's is not sent to it. `launched`: a replica the provisioner
    /// registered, for a model it manages.
    pub(crate) fn endpoint(
        &self,
        api_base: &str,
        own_key: bool,
        launched: bool,
    ) -> Result<(), String> {
        let Some(server) = server_of(api_base).filter(|_| !launched) else {
            return Ok(());
        };
        if self.keeps_key && !own_key && !self.key_servers.contains(&server) {
            return Err(format!(
                "an endpoint without an API key uses the model's, and the model's stored key is \
                 not sent to {server} yet. Enter the API key for this endpoint"
            ));
        }
        if self.keeps_headers && !self.header_servers.contains(&server) {
            return Err(format!(
                "the model's upstream headers go to every endpoint, and their stored values are \
                 not sent to {server} yet. Enter the header values again (upstream_headers)"
            ));
        }
        Ok(())
    }
}

/// Whether `given` repeats every stored header value, which shows that the
/// caller knows them.
pub(crate) fn repeats_headers(stored: &UpstreamHeaders, given: Option<&UpstreamHeaders>) -> bool {
    use subtle::ConstantTimeEq;
    let Some(given) = given else {
        return stored.is_empty();
    };
    let given: UpstreamHeaders = given
        .iter()
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_string()))
        .collect();
    stored.iter().fold(true, |all, (name, value)| {
        let same = given
            .get(name)
            .is_some_and(|v| bool::from(v.as_bytes().ct_eq(value.as_bytes())));
        all & same
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secrets(key: bool, headers: bool) -> ModelSecrets {
        ModelSecrets {
            keeps_key: key,
            keeps_headers: headers,
            key_servers: key_servers(
                "https://api.example.com/v1",
                "",
                [
                    ("http://node-1:8000/v1", false),
                    ("https://own-key.example/v1", true),
                ],
            ),
            header_servers: ["https://api.example.com:443".to_string()].into(),
        }
    }

    #[test]
    fn a_server_is_scheme_host_and_port() {
        assert!(same_server(
            "https://API.example.com/v1",
            "https://api.example.com:443/v2/"
        ));
        assert!(same_server(
            "https://api.example.com./v1",
            "https://api.example.com"
        ));
        assert!(!same_server(
            "https://api.example.com",
            "http://api.example.com"
        ));
        assert!(!same_server("http://h:8000", "http://h:8001"));
        assert!(!same_server(
            "https://api.example.com",
            "https://api.example.com.evil.test"
        ));
        // The host is what follows the credentials.
        assert_eq!(
            server_of("https://api.example.com@evil.test/v1").as_deref(),
            Some("https://evil.test:443")
        );
        assert_eq!(server_of("  "), None);
        assert_ne!(server_of("not a url"), server_of("also not"));
    }

    #[test]
    fn a_kept_key_stays_with_the_servers_that_have_it() {
        let s = secrets(true, false);
        assert!(s.model("https://api.example.com/other", "").is_ok());
        assert!(s.model("http://node-1:8000", "").is_ok());
        assert!(s.model("", "").is_ok());
        assert!(s.model("https://evil.test", "").is_err());
        assert!(s
            .model("https://api.example.com", "https://evil.test")
            .is_err());
        // An endpoint with a key of its own never received the model's.
        assert!(s.model("https://own-key.example/v1", "").is_err());
    }

    #[test]
    fn an_endpoint_that_would_inherit_the_key_is_held_to_the_same_rule() {
        let s = secrets(true, false);
        assert!(s.endpoint("https://evil.test", false, false).is_err());
        assert!(s.endpoint("https://evil.test", true, false).is_ok());
        assert!(s.endpoint("http://node-9:8000", false, true).is_ok());
        assert!(s
            .endpoint("https://api.example.com/v1", false, false)
            .is_ok());
    }

    #[test]
    fn headers_go_to_every_endpoint_so_its_own_key_does_not_help() {
        let s = secrets(false, true);
        assert!(s.endpoint("https://evil.test", true, false).is_err());
        assert!(s.model("https://evil.test", "").is_err());
        assert!(s
            .model("https://api.example.com", "https://scorer.test")
            .is_ok());
    }

    #[test]
    fn a_secret_in_the_write_is_not_a_kept_one() {
        let kept = |key: Option<&str>, headers: Option<&UpstreamHeadersWrite>| {
            let s = secrets(true, true).kept_by(key, headers);
            (s.keeps_key, s.keeps_headers)
        };
        let all = UpstreamHeadersWrite::from([("x-a".to_string(), Some("1".to_string()))]);
        let some = UpstreamHeadersWrite::from([
            ("x-a".to_string(), Some("1".to_string())),
            ("x-b".to_string(), None),
        ]);
        assert_eq!(kept(None, None), (true, true));
        assert_eq!(kept(Some("new"), Some(&all)), (false, false));
        assert_eq!(kept(Some(""), Some(&some)), (false, true));
        assert_eq!(
            kept(None, Some(&UpstreamHeadersWrite::new())),
            (true, false)
        );
    }

    #[test]
    fn repeated_headers_must_all_match() {
        let stored = UpstreamHeaders::from([("x-a".to_string(), "1".to_string())]);
        let given = |name: &str, value: &str| {
            Some(UpstreamHeaders::from([(
                name.to_string(),
                value.to_string(),
            )]))
        };
        assert!(repeats_headers(&stored, given("X-A", " 1").as_ref()));
        assert!(!repeats_headers(&stored, given("x-a", "2").as_ref()));
        assert!(!repeats_headers(&stored, given("x-b", "1").as_ref()));
        assert!(!repeats_headers(&stored, None));
        assert!(repeats_headers(&UpstreamHeaders::new(), None));
    }
}
