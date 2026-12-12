use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicUsize, Ordering};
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

pub struct NetworkPolicy {
    fetch: Option<Vec<UrlPattern>>,
    websocket: Option<Vec<UrlPattern>>,
    requests: Mutex<Vec<Weak<Cancel>>>,
    partition: u64,
    installed: std::sync::atomic::AtomicBool,
}

impl NetworkPolicy {
    pub fn new(
        fetch: Option<&[String]>,
        websocket: Option<&[String]>,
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
            fetch: fetch.map(compile).transpose()?,
            websocket: websocket.map(compile).transpose()?,
            requests: Mutex::default(),
            partition: NEXT.fetch_add(1, Ordering::Relaxed),
            installed: Default::default(),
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

    pub(crate) fn check(&self, raw: &str, websocket: bool) -> Result<AddressPolicy, String> {
        if encoded_path(raw) {
            return Err("The URL contains an encoded path separator or dot".into());
        }
        let url = url::Url::parse(raw).map_err(|_| "The grant requires an absolute network URL")?;
        let (patterns, secure, plain) = if websocket {
            (&self.websocket, "wss", "ws")
        } else {
            (&self.fetch, "https", "http")
        };
        let host = url.host_str().ok_or("The URL must name a host")?;
        let mut allowed = false;
        let mut literal = false;
        for pattern in patterns.as_deref().unwrap_or_default() {
            if (url.scheme() == secure || (url.scheme() == plain && pattern.protocol() == plain))
                && pattern
                    .test(UrlPatternMatchInput::Url(url.clone()))
                    .unwrap_or(false)
            {
                allowed = true;
                // URLPattern escapes colons in literal IPv6 hostnames.
                literal |= pattern.hostname().replace("\\:", ":") == host;
            }
        }
        if !allowed {
            return Err("The URL is outside the isolate's network grant".into());
        }
        let localhost = literal && host.eq_ignore_ascii_case("localhost");
        let ip = literal
            .then(|| host.trim_matches(['[', ']']).parse().ok())
            .flatten();
        Ok(AddressPolicy {
            partition: self.partition,
            localhost,
            ip,
        })
    }

    pub(crate) fn start(&self, cancel: &Arc<Cancel>) -> Result<(), &'static str> {
        let mut requests = self.requests.lock().unwrap();
        let before = requests.len();
        requests.retain(|c| c.strong_count() != 0);
        released(before - requests.len());
        if requests.len() >= PER_ISOLATE {
            return Err("The isolate already has 6 network requests and WebSockets open; await a request or close a WebSocket before starting another");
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

    pub(super) fn close(&self) {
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
    path.as_bytes().windows(3).any(|s| {
        s.eq_ignore_ascii_case(b"%2f")
            || s.eq_ignore_ascii_case(b"%5c")
            || s.eq_ignore_ascii_case(b"%2e")
    })
}

#[derive(Default, Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub(crate) struct AddressPolicy {
    pub(crate) partition: u64,
    localhost: bool,
    ip: Option<IpAddr>,
}

impl AddressPolicy {
    pub(crate) fn allows(self, addr: IpAddr) -> bool {
        self.partition == 0
            || self.ip == Some(addr)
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
