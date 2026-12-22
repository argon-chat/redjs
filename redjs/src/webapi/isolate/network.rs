use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};

use super::super::http::Cancel;
use urlpattern::quirks::{self, StringOrInit};
use urlpattern::{UrlPattern, UrlPatternMatchInput};

/// Requests and WebSockets one isolate may have open.
pub(crate) const PER_ISOLATE: usize = 6;
/// All isolates together, so the process-wide caps (64 WebSockets, 64 requests in flight in
/// blocking builds) always keep 16 for the app.
pub(crate) const ALL_ISOLATES: usize = 48;
static ACTIVE: AtomicUsize = AtomicUsize::new(0);

fn released(n: usize) {
    if n > 0 {
        ACTIVE.fetch_sub(n, Ordering::AcqRel);
    }
}

/// Maximum Set-Cookie fields processed per isolate response.
pub const MAX_COOKIE_FIELDS: usize = 256;

/// HTTP cookie access for an isolate, called on network threads after the URL grant check.
pub trait NetworkCookies: Send + Sync {
    fn header(&self, url: &str) -> Option<String>;
    fn store(&self, url: &str, values: &[&str], policy: &NetworkPolicy);
}

impl NetworkCookies for super::super::cookies::CookieJar {
    fn header(&self, url: &str) -> Option<String> {
        self.header_for(
            &url::Url::parse(url).ok()?,
            super::super::cookies::Api::Http,
        )
    }

    fn store(&self, url: &str, values: &[&str], policy: &NetworkPolicy) {
        if let Ok(url) = url::Url::parse(url) {
            self.store_fields(&url, values, policy);
        }
    }
}

type AddressLog = Box<dyn Fn(&str, std::net::SocketAddr) + Send + Sync>;
type CertificateLog = Arc<dyn Fn(&str, &str) + Send + Sync>;

pub struct NetworkPolicy {
    certificate_log: std::sync::OnceLock<CertificateLog>,
    pub(crate) pins: super::super::http::tls::Pins,
    pub(crate) cookies: Option<Arc<dyn NetworkCookies>>,
    cache: std::sync::OnceLock<Weak<super::super::http::cache::Cache>>,
    fetch: Option<Vec<UrlPattern>>,
    websocket: Option<Vec<UrlPattern>>,
    requests: Mutex<Vec<Weak<Cancel>>>,
    partition: u64,
    installed: AtomicBool,
    closed: AtomicBool,
    pub(crate) address_log: std::sync::OnceLock<AddressLog>,
}

impl NetworkPolicy {
    pub fn new(
        fetch: Option<&[String]>,
        websocket: Option<&[String]>,
    ) -> Result<Arc<Self>, String> {
        Self::with_cookies(fetch, websocket, None)
    }

    /// The optional store handles both transports. A missing store disables cookies.
    pub fn with_cookies(
        fetch: Option<&[String]>,
        websocket: Option<&[String]>,
        cookies: Option<Arc<dyn NetworkCookies>>,
    ) -> Result<Arc<Self>, String> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        fn compile(patterns: &[String]) -> Result<Vec<UrlPattern>, String> {
            patterns
                .iter()
                .map(|pattern| {
                    let input = StringOrInit::String(pattern.as_str().into());
                    quirks::process_construct_pattern_input(input, None)
                        .and_then(|init| quirks::parse_pattern_as_lib(init, Default::default()))
                        .map_err(|e| format!("Invalid URLPattern {pattern:?}: {e}"))
                })
                .collect()
        }
        Ok(Arc::new(Self {
            pins: Default::default(),
            certificate_log: Default::default(),
            cookies,
            cache: Default::default(),
            fetch: fetch.map(compile).transpose()?,
            websocket: websocket.map(compile).transpose()?,
            requests: Mutex::default(),
            partition: NEXT.fetch_add(1, Ordering::Relaxed),
            installed: Default::default(),
            closed: AtomicBool::new(false),
            address_log: Default::default(),
        }))
    }

    #[cfg_attr(not(feature = "workers"), allow(dead_code))]
    pub(super) fn has_fetch(&self) -> bool {
        self.fetch.is_some()
    }
    #[cfg_attr(not(feature = "workers"), allow(dead_code))]
    pub(super) fn has_websocket(&self) -> bool {
        self.websocket.is_some()
    }

    pub(crate) fn report_certificate(&self, origin: &str, fingerprint: String) {
        use std::sync::{
            mpsc::{sync_channel, SyncSender},
            OnceLock,
        };
        type Notice = (CertificateLog, String, String);
        static NOTICES: OnceLock<SyncSender<Notice>> = OnceLock::new();
        let Some(log) = self.certificate_log.get() else {
            return;
        };
        // A host logger may itself perform a synchronous fetch. Never wait for it on the network loop.
        let tx = NOTICES.get_or_init(|| {
            let (send, recv) = sync_channel::<Notice>(64);
            let _ = std::thread::Builder::new()
                .name("redjs-certificate-log".into())
                .spawn(move || {
                    for (log, name, fp) in recv {
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            log(&name, &fp)
                        }));
                    }
                });
            send
        });
        let _ = tx.try_send((log.clone(), origin.to_owned(), fingerprint));
    }

    /// Reports refused leaf certificates asynchronously. A full log queue drops new messages.
    pub fn on_certificate_refused(
        &self,
        log: impl Fn(&str, &str) + Send + Sync + 'static,
    ) -> Result<(), &'static str> {
        self.certificate_log
            .set(Arc::new(log))
            .map_err(|_| "Certificate logger already installed")
    }

    /// Binds a private cache before this policy is installed.
    pub fn bind_cache(
        &self,
        cache: &Arc<super::super::http::cache::Cache>,
    ) -> Result<(), &'static str> {
        if self.installed.load(Ordering::Acquire) || self.fetch.as_ref().is_none_or(Vec::is_empty) {
            return Err("Bind a cache to a fresh fetch grant");
        }
        self.cache
            .set(Arc::downgrade(cache))
            .map_err(|_| "This policy already has a cache")
    }

    pub(crate) fn cache(&self) -> Option<Arc<super::super::http::cache::Cache>> {
        if self.closed() {
            return None;
        }
        self.cache.get()?.upgrade()
    }

    /// Reports addresses to the host only when the grant excludes every DNS answer.
    pub fn on_address_refused(
        &self,
        log: impl Fn(&str, std::net::SocketAddr) + Send + Sync + 'static,
    ) -> Result<(), &'static str> {
        self.address_log
            .set(Box::new(log))
            .map_err(|_| "Address logger already installed")
    }

    /// Stops cookie access as soon as the host terminates the isolate.
    pub fn revoke_cookies(&self) {
        self.closed.store(true, Ordering::Release);
    }

    pub(crate) fn cache_scope(&self) -> u64 {
        self.partition
    }
    pub(crate) fn closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub(crate) fn allows_domain(&self, domain: &str) -> bool {
        self.fetch
            .iter()
            .chain(&self.websocket)
            .flatten()
            .any(|pattern| {
                let base = pattern.hostname().trim_start_matches("*.");
                !base.is_empty()
                    && base
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
                    && super::super::cookies::domain_match(domain, base)
            })
    }

    /// Serves one helper operation under this policy. No fields means a header lookup.
    pub fn cookie_request(
        &self,
        url: &str,
        fields: Option<&[&str]>,
    ) -> Result<Option<String>, String> {
        self.check(url, url.starts_with("ws:") || url.starts_with("wss:"))?;
        let jar = self
            .cookies
            .as_ref()
            .filter(|_| !self.closed())
            .ok_or("Cookie access is disabled")?;
        match fields {
            None => Ok(jar.header(url)),
            Some(values) if values.len() <= MAX_COOKIE_FIELDS => {
                jar.store(url, values, self);
                Ok(None)
            }
            Some(_) => Err("Too many Set-Cookie fields".into()),
        }
    }

    pub(crate) fn store_cookies(&self, url: &url::Url, headers: &[(String, String)]) {
        if let Some(jar) = self.cookies.as_ref().filter(|_| !self.closed()) {
            let values: Vec<_> = headers
                .iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case("set-cookie"))
                .take(MAX_COOKIE_FIELDS)
                .map(|(_, v)| v.as_str())
                .collect();
            if !values.is_empty() {
                jar.store(url.as_str(), &values, self);
            }
        }
    }

    /// Pins can only narrow a fresh grant. Each request still checks its full URL and dial address.
    pub fn bind_pins(self: &mut Arc<Self>, grants: &[(String, Vec<String>)]) -> Result<(), String> {
        use super::super::http::tls;
        let policy = Arc::get_mut(self).ok_or("Bind pins before sharing the network policy")?;
        if policy.installed.load(Ordering::Acquire) {
            return Err("Bind pins before installing the network policy".into());
        }
        let mut pins = tls::Pins::new();
        for (raw, values) in grants {
            let origin = tls::origin(raw)?;
            let url = url::Url::parse(&origin).map_err(|_| "Invalid pin origin")?;
            let patterns = if url.scheme() == "wss" {
                &policy.websocket
            } else {
                &policy.fetch
            };
            let covered = patterns.iter().flatten().any(|pattern| {
                let init = urlpattern::UrlPatternInit {
                    protocol: Some(pattern.protocol().into()),
                    hostname: Some(pattern.hostname().into()),
                    port: Some(pattern.port().into()),
                    ..Default::default()
                };
                quirks::parse_pattern_as_lib(init, Default::default()).is_ok_and(|p: UrlPattern| {
                    p.test(UrlPatternMatchInput::Url(url.clone()))
                        .unwrap_or(false)
                })
            });
            if !covered || values.is_empty() {
                return Err("Each certificate pin needs a matching fetch or WebSocket origin and at least one fingerprint".into());
            }
            for fp in values {
                tls::insert(&mut pins, origin.clone(), fp)?;
            }
        }
        policy.pins = pins;
        Ok(())
    }

    pub(crate) fn check(&self, raw: &str, websocket: bool) -> Result<AddressPolicy, String> {
        self.check_path(raw, websocket, encoded_path(raw))
    }

    pub(crate) fn check_path(
        &self,
        raw: &str,
        websocket: bool,
        encoded: bool,
    ) -> Result<AddressPolicy, String> {
        let url = url::Url::parse(raw).map_err(|_| "The grant requires an absolute network URL")?;
        if self.closed() {
            return Err("The isolate has closed".into());
        }
        let (patterns, secure, plain) = if websocket {
            (&self.websocket, "wss", "ws")
        } else {
            (&self.fetch, "https", "http")
        };
        let host = url.host_str().ok_or("The URL must name a host")?;
        let mut allowed = false;
        let mut literal = false;
        let mut private = Vec::new();
        for pattern in patterns.as_deref().unwrap_or_default() {
            if !(url.scheme() == secure || (url.scheme() == plain && pattern.protocol() == plain))
                || (encoded && (websocket || !matches!(pattern.pathname(), "*" | "/*")))
            {
                continue;
            }
            if pattern
                .test(UrlPatternMatchInput::Url(url.clone()))
                .unwrap_or(false)
            {
                allowed = true;
                // URLPattern escapes colons in literal IPv6 hostnames.
                literal |= pattern.hostname().replace("\\:", ":") == host;
            } else if !websocket && url.domain().is_some() {
                let name = pattern.hostname().replace("\\:", ":");
                if let Ok(ip) = name.trim_matches(['[', ']']).parse::<IpAddr>() {
                    let mut destination = url.clone();
                    if destination.set_ip_host(ip).is_ok()
                        && pattern
                            .test(UrlPatternMatchInput::Url(destination))
                            .unwrap_or(false)
                    {
                        private.push(ip);
                    }
                }
            }
        }
        if !allowed {
            return Err("The URL is outside the isolate's network grant".into());
        }
        let localhost = literal && host.eq_ignore_ascii_case("localhost");
        let ip = literal
            .then(|| host.trim_matches(['[', ']']).parse().ok())
            .flatten();
        let policy = AddressPolicy {
            partition: self.partition,
            localhost,
            ip,
            private: private.into_boxed_slice(),
        };
        if let Ok(address) = host.trim_matches(['[', ']']).parse() {
            if !policy.allows(address) {
                return Err("The address is outside the network grant".into());
            }
        }
        Ok(policy)
    }

    pub(crate) fn start(&self, cancel: &Arc<Cancel>) -> Result<(), &'static str> {
        let mut requests = self.requests.lock().unwrap();
        if self.closed() {
            return Err("The isolate has closed");
        }
        let before = requests.len();
        requests.retain(|c| c.strong_count() != 0);
        released(before - requests.len());
        if requests.len() >= PER_ISOLATE {
            return Err("The isolate already has 6 network requests and WebSockets open; read or cancel a response, or close a WebSocket, before starting another");
        }
        ACTIVE
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < ALL_ISOLATES).then_some(n + 1)
            })
            .map_err(|_| "Isolates already have 48 network requests and WebSockets open, the most the host allows them; retry after some finish")?;
        requests.push(Arc::downgrade(cancel));
        Ok(())
    }

    pub(crate) fn finish(&self, cancel: &Arc<Cancel>) {
        let mut requests = self.requests.lock().unwrap();
        let before = requests.len();
        requests.retain(|r| r.as_ptr() != Arc::as_ptr(cancel));
        released(before - requests.len());
    }

    /// `false` when another context already has this policy: each isolate needs its own.
    #[cfg_attr(not(feature = "workers"), allow(dead_code))]
    pub(super) fn claim(&self) -> bool {
        !self.installed.swap(true, Ordering::AcqRel)
    }

    /// Reject new requests and abort all sockets and requests of this isolate.
    pub fn close(&self) {
        self.revoke_cookies();
        let drained: Vec<_> = self.requests.lock().unwrap().drain(..).collect();
        released(drained.len());
        for request in drained.into_iter().filter_map(|r| r.upgrade()) {
            request.abort();
        }
    }
}

impl Drop for NetworkPolicy {
    fn drop(&mut self) {
        released(self.requests.get_mut().map_or(0, |r| r.len()));
        #[cfg(feature = "net-h2")]
        super::super::http::pool::forget_partition(self.partition);
    }
}

pub(crate) fn encoded_path(input: &str) -> bool {
    let path = input.split(['?', '#']).next().unwrap_or_default();
    fn dangerous(path: &[u8]) -> bool {
        path.windows(3).any(|s| {
            s.eq_ignore_ascii_case(b"%2f")
                || s.eq_ignore_ascii_case(b"%5c")
                || s.eq_ignore_ascii_case(b"%2e")
        })
    }
    if dangerous(path.as_bytes()) {
        return true;
    }
    if !path.contains("%25") {
        return false;
    }
    let decoded = super::super::fsutil::percent_decode(path);
    dangerous(&decoded) || decoded.windows(3).any(|s| s == b"%25")
}

#[derive(Default, Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct AddressPolicy {
    pub(crate) partition: u64,
    localhost: bool,
    ip: Option<IpAddr>,
    private: Box<[IpAddr]>,
}

impl AddressPolicy {
    pub(crate) fn allows(&self, addr: IpAddr) -> bool {
        self.partition == 0
            || self.ip == Some(addr)
            || self.private.contains(&addr)
            || (self.localhost && addr.is_loopback())
            || public_address(addr)
    }
}

/// Whether a DNS result can be dialled under a name or wildcard grant.
pub fn public_address(addr: IpAddr) -> bool {
    fn public_v4(ip: Ipv4Addr) -> bool {
        let [a, b, _, _] = ip.octets();
        !(ip.is_private()
            || ip.is_link_local()
            || ip.is_loopback()
            || a == 0
            || a >= 224
            || (a == 100 && (64..128).contains(&b))
            || (a == 198 && (18..=19).contains(&b)))
    }
    match addr {
        IpAddr::V4(ip) => public_v4(ip),
        IpAddr::V6(ip) => {
            let s = ip.segments();
            if let Some(v4) = ip.to_ipv4() {
                return public_v4(v4);
            }
            if s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
                return public_v4(Ipv4Addr::from((u32::from(s[6]) << 16) | u32::from(s[7])));
            }
            if s[0] == 0x2002 {
                return public_v4(Ipv4Addr::from((u32::from(s[1]) << 16) | u32::from(s[2])));
            }
            // Locally translated NAT64 and Teredo destinations depend on the translator.
            s[0] & 0xe000 == 0x2000 && s[..2] != [0x2001, 0]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_domains_stay_within_grant_suffixes_and_closed_stores_ignore_late_fields() {
        let jar = Arc::new(crate::webapi::cookies::CookieJar::new(None));
        let policy = NetworkPolicy::with_cookies(
            Some(&[
                "https://a.host.test/*".into(),
                "https://b.host.test/*".into(),
            ]),
            Some(&["wss://*.group.host.test/*".into()]),
            Some(jar.clone()),
        )
        .unwrap();
        let a = "https://a.host.test/";
        policy
            .cookie_request(a, Some(&["private=1; Domain=host.test"]))
            .unwrap();
        assert_eq!(
            policy.cookie_request(a, None).unwrap().as_deref(),
            Some("private=1")
        );
        assert!(jar.get(Some(a))[0].host_only);
        assert!(policy
            .cookie_request("https://b.host.test/", None)
            .unwrap()
            .is_none());
        policy
            .cookie_request(
                "wss://a.group.host.test/",
                Some(&["shared=1; Domain=group.host.test"]),
            )
            .unwrap();
        assert_eq!(
            policy
                .cookie_request("wss://b.group.host.test/", None)
                .unwrap()
                .as_deref(),
            Some("shared=1")
        );
        let fields = vec!["x=1"; MAX_COOKIE_FIELDS + 1];
        assert!(policy.cookie_request(a, Some(&fields)).is_err());
        let headers: Vec<_> = (0..=MAX_COOKIE_FIELDS)
            .map(|i| ("set-cookie".into(), format!("n={i}")))
            .collect();
        policy.store_cookies(&url::Url::parse(a).unwrap(), &headers);
        assert_eq!(
            jar.get(Some(a)).last().unwrap().value,
            (MAX_COOKIE_FIELDS - 1).to_string()
        );
        policy.close();
        assert!(policy.check(a, false).is_err());
        assert!(policy.start(&Arc::new(Cancel::default())).is_err());
        jar.clear();
        policy.store_cookies(&url::Url::parse(a).unwrap(), &headers);
        assert!(policy.cookie_request(a, Some(&["late=1"])).is_err());
        assert!(jar.get(None).is_empty());
    }

    #[test]
    fn checks_the_matching_pattern_before_allowing_a_private_address() {
        let p = NetworkPolicy::new(
            Some(&[
                "https://*/public/*".into(),
                "https://localhost/private/*".into(),
            ]),
            None,
        )
        .unwrap();
        let local = "127.0.0.1".parse().unwrap();
        let grant = |url| p.check(url, false).unwrap();
        assert!(grant("https://localhost/private/a").allows(local));
        assert!(!grant("https://localhost/public/a").allows(local));
        assert!(!grant("https://example.com/public/a").allows(local));
        assert!(p.check("http://example.com/public/a", false).is_err());
        assert!(p.check("https://example.com/public/%2e/a", false).is_err());
    }

    #[test]
    fn names_reach_only_explicitly_granted_private_destinations() {
        let policy = NetworkPolicy::new(
            Some(&[
                "http://box.test:8096/*".into(),
                "https://box.test:8096/*".into(),
                "*://10.0.0.4:8096/*".into(),
                "http://127.0.0.1:8096/*".into(),
                "http://10.0.0.1:1234/*".into(),
                "https://10.0.0.2:8096/*".into(),
                "http://198.19.1.1:8096/*".into(),
                "http://10.0.0.3:8096/media/*".into(),
            ]),
            None,
        )
        .unwrap();
        let p = policy.check("http://box.test:8096/home", false).unwrap();
        let tls = policy.check("https://box.test:8096/home", false).unwrap();
        let wildcard = "10.0.0.4".parse().unwrap();
        assert!(tls.allows(wildcard));
        assert!(!p.allows(wildcard));
        for ip in ["127.0.0.1", "198.19.1.1"] {
            assert!(p.allows(ip.parse().unwrap()));
        }
        for ip in [
            "127.0.0.2",
            "10.0.0.1",
            "10.0.0.2",
            "10.0.0.3",
            "198.19.1.2",
        ] {
            assert!(!p.allows(ip.parse().unwrap()));
        }
    }

    #[test]
    fn classifies_the_addresses_the_transport_dials() {
        for denied in [
            "0.0.0.0",
            "127.2.3.4",
            "10.1.2.3",
            "100.64.0.1",
            "198.19.1.1",
            "169.254.1.2",
            "255.255.255.255",
            "224.1.2.3",
            "::",
            "::1",
            "fc00::1",
            "fe80::1",
            "::ffff:192.168.1.2",
            "64:ff9b::7f00:1",
            "2002:a00:1::",
            "ff02::1",
        ] {
            assert!(!public_address(denied.parse().unwrap()), "{denied}");
        }
        assert!(public_address("8.8.8.8".parse().unwrap()));
        assert!(public_address("2606:4700:4700::1111".parse().unwrap()));
    }

    /// The tests that start requests share the count of all isolates.
    static ACTIVE_TESTS: Mutex<()> = Mutex::new(());

    #[test]
    fn isolates_together_keep_a_share_of_requests_for_the_app() {
        let _active = ACTIVE_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let policies: Vec<_> = (0..ALL_ISOLATES / PER_ISOLATE + 1)
            .map(|_| NetworkPolicy::new(Some(&[]), None).unwrap())
            .collect();
        let requests: Vec<_> = (0..ALL_ISOLATES + 1).map(|_| Cancel::new()).collect();
        let (full, last) = policies.split_at(ALL_ISOLATES / PER_ISOLATE);
        for (policy, batch) in full.iter().zip(requests.chunks(PER_ISOLATE)) {
            for request in batch {
                policy.start(request).unwrap();
            }
        }
        let spare = &requests[ALL_ISOLATES];
        assert!(last[0].start(spare).is_err());
        drop(policies);
        let fresh = NetworkPolicy::new(Some(&[]), None).unwrap();
        fresh.start(spare).unwrap();
        fresh.finish(spare);
    }

    #[test]
    fn limits_active_requests_per_owner_and_releases_slots_on_completion() {
        let _active = ACTIVE_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let first = NetworkPolicy::new(Some(&[]), None).unwrap();
        let second = NetworkPolicy::new(None, Some(&[])).unwrap();
        assert!(first.has_fetch() && !first.has_websocket());
        assert!(second.has_websocket() && !second.has_fetch());
        assert!(first.check("https://example.test/", false).is_err());
        assert_ne!(first.partition, second.partition);
        let requests: Vec<_> = (0..7).map(|_| Cancel::new()).collect();
        for request in &requests[..6] {
            first.start(request).unwrap();
        }
        assert!(first.start(&requests[6]).is_err());
        second.start(&requests[6]).unwrap();
        first.finish(&requests[0]);
        first.start(&requests[6]).unwrap();
    }
}
