//! Exact leaf-certificate pins, selected separately for every HTTPS or WSS hop.

use super::{Cancel, HttpError, Polled, Wait};
use native_tls::{Certificate, TlsConnector, TlsStream};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::net::{SocketAddr, TcpStream};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use url::Url;

const DIAGNOSTIC_LIMIT: Duration = Duration::from_millis(500);

type DigestBytes = [u8; 32];
type Set = Arc<Vec<DigestBytes>>;
pub(crate) type Pins = BTreeMap<String, Set>;
static APP: RwLock<Pins> = RwLock::new(BTreeMap::new());

pub(crate) fn origin(raw: &str) -> Result<String, &'static str> {
    let bad = "Use an https:// or wss:// origin without credentials, path, query or fragment";
    let url = Url::parse(raw).map_err(|_| bad)?;
    let (scheme, authority) = raw.split_once("://").ok_or(bad)?;
    let authority = authority.strip_suffix('/').unwrap_or(authority);
    if !scheme.eq_ignore_ascii_case(url.scheme())
        || !matches!(url.scheme(), "https" | "wss")
        || url.host().is_none()
        || authority.is_empty()
        || authority.contains(['@', '/', '\\', '?', '#'])
        || raw.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(bad);
    }
    Ok(url.origin().ascii_serialization())
}

fn digest(raw: &str) -> Result<DigestBytes, &'static str> {
    let bad = "Use the SHA-256 leaf certificate fingerprint as 64 hex digits, optionally separated into bytes by colons";
    if !raw.is_ascii() || !matches!(raw.len(), 64 | 95) {
        return Err(bad);
    }
    let mut bytes = [0; 32];
    let stride = if raw.len() == 64 { 2 } else { 3 };
    for (i, b) in bytes.iter_mut().enumerate() {
        let n = i * stride;
        if stride == 3 && i != 0 && raw.as_bytes()[n - 1] != b':' {
            return Err(bad);
        }
        *b = u8::from_str_radix(&raw[n..n + 2], 16).map_err(|_| bad)?;
        if !raw.as_bytes()[n].is_ascii_hexdigit() {
            return Err(bad);
        }
    }
    Ok(bytes)
}
fn hex(bytes: &DigestBytes) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(64);
    for b in bytes {
        write!(s, "{b:02x}").unwrap();
    }
    s
}
pub(crate) fn insert(
    pins: &mut Pins,
    name: String,
    fingerprint: &str,
) -> Result<bool, &'static str> {
    let d = digest(fingerprint)?;
    let set = Arc::make_mut(pins.entry(name).or_default());
    match set.binary_search(&d) {
        Ok(_) => Ok(false),
        Err(i) => {
            set.insert(i, d);
            Ok(true)
        }
    }
}

/// Adds one exact leaf certificate for this app until removed or the process exits.
pub fn add_certificate_pin(name: &str, fingerprint: &str) -> Result<bool, &'static str> {
    let name = origin(name)?;
    insert(&mut APP.write().unwrap(), name, fingerprint)
}

/// Returns whether this exact origin and fingerprint were present.
pub fn remove_certificate_pin(name: &str, fingerprint: &str) -> Result<bool, &'static str> {
    let name = origin(name)?;
    let d = digest(fingerprint)?;
    let mut map = APP.write().unwrap();
    let Some(set) = map.get_mut(&name) else {
        return Ok(false);
    };
    let Ok(i) = set.binary_search(&d) else {
        return Ok(false);
    };
    Arc::make_mut(set).remove(i);
    if set.is_empty() {
        map.remove(&name);
    }
    Ok(true)
}

/// The app's current (origin, SHA-256 fingerprint) pairs.
pub fn certificate_pins() -> Vec<(String, String)> {
    APP.read()
        .unwrap()
        .iter()
        .flat_map(|(name, set)| set.iter().map(|d| (name.clone(), hex(d))))
        .collect()
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub(crate) struct Trust {
    origin: String,
    pins: Option<Set>,
}

impl Trust {
    pub(crate) fn select(url: &Url, policy: Option<&super::NetworkPolicy>) -> Self {
        if !matches!(url.scheme(), "https" | "wss") {
            return Self {
                origin: String::new(),
                pins: None,
            };
        }
        let origin = url.origin().ascii_serialization();
        let pins = match policy {
            Some(p) => p.pins.get(&origin).cloned(),
            None => APP.read().unwrap().get(&origin).cloned(),
        };
        Self { origin, pins }
    }
    pub(super) fn pinned(&self) -> bool {
        self.pins.is_some()
    }

    fn refused(&self, cancel: &Cancel, bytes: &DigestBytes) {
        let fp = hex(bytes);
        if let Some(policy) = &cancel.policy {
            policy.report_certificate(&self.origin, fp);
        } else {
            let _ = cancel.state.certificate.set((self.origin.clone(), fp));
        }
    }

    fn verify(
        &self,
        cancel: &Cancel,
        leaf: impl FnOnce() -> Result<Option<Certificate>, native_tls::Error>,
    ) -> Result<(), HttpError> {
        let Some(pins) = &self.pins else {
            return Ok(());
        };
        let d = presented(leaf()).ok_or_else(|| {
            HttpError::network("TLS peer did not supply a readable leaf certificate")
        })?;
        if pins.binary_search(&d).is_err() {
            self.refused(cancel, &d);
            return Err(HttpError::network(format!(
                "TLS certificate did not match a pin for {}",
                self.origin
            )));
        }
        Ok(())
    }

    pub(super) fn connect(
        &self,
        host: &str,
        stream: Polled,
        cancel: &Cancel,
        budget: Duration,
    ) -> Result<TlsStream<Polled>, HttpError> {
        let peer = (cancel.diagnose_certificate && !self.pinned())
            .then(|| stream.tcp().peer_addr().ok())
            .flatten();
        let start = std::time::Instant::now();
        match connector(self.pinned(), false)?.connect(host, stream) {
            Ok(tls) => {
                self.verify(cancel, || tls.peer_certificate())?;
                Ok(tls)
            }
            Err(_) if cancel.is_aborted() => Err(HttpError::new(
                super::ErrorKind::Aborted,
                "the request was aborted",
            )),
            Err(_) if start.elapsed() >= budget => Err(HttpError::network(format!(
                "TLS handshake with {host} timed out"
            ))),
            Err(native_tls::HandshakeError::WouldBlock(_)) => Err(HttpError::network(format!(
                "TLS handshake with {host} stalled"
            ))),
            Err(native_tls::HandshakeError::Failure(e)) => {
                if let Some(addr) = peer.filter(|_| certificate_error(&e)) {
                    cancel.disarm();
                    if let Some(d) =
                        inspect(host, addr, cancel, budget.saturating_sub(start.elapsed()))
                    {
                        self.refused(cancel, &d);
                    }
                }
                Err(HttpError::network(format!(
                    "TLS handshake with {host} failed: {e}"
                )))
            }
        }
    }

    #[cfg(feature = "net-h2")]
    pub(super) async fn connect_async(
        &self,
        host: &str,
        stream: tokio::net::TcpStream,
        diagnostic: &mut Option<SocketAddr>,
        cancel: &Cancel,
    ) -> Result<tokio_native_tls::TlsStream<tokio::net::TcpStream>, HttpError> {
        let tls = tokio_native_tls::TlsConnector::from(connector(self.pinned(), true)?);
        let peer = (cancel.diagnose_certificate && !self.pinned())
            .then(|| stream.peer_addr().ok())
            .flatten();
        match tls.connect(host, stream).await {
            Ok(tls) => {
                self.verify(cancel, || tls.get_ref().peer_certificate())?;
                Ok(tls)
            }
            Err(e) => {
                *diagnostic = peer.filter(|_| certificate_error(&e));
                Err(HttpError::network(format!(
                    "TLS handshake with {host} failed: {e}"
                )))
            }
        }
    }
}

// native-tls erases the backend error types. Match only local verification
// failures, never protocol alerts, client certificate requests or I/O errors.
fn certificate_error(error: &native_tls::Error) -> bool {
    #[cfg(windows)]
    {
        let message = error.to_string();
        // Schannel reports a CERT_E_* chain status or a corresponding SEC_E_*.
        (0x800b0101u32..=0x800b0114)
            .chain([0x80090322, 0x80090325, 0x80090327, 0x80090328])
            .any(|code| message.ends_with(&format!("(os error {})", code as i32)))
    }
    #[cfg(target_vendor = "apple")]
    {
        // Security.framework exposes the numeric OSStatus only in Debug.
        let detail = format!("{error:?}");
        let status = detail
            .strip_prefix("Error { code: ")
            .and_then(|s| s.split([',', ' ']).next())
            .and_then(|s| s.parse::<i32>().ok());
        matches!(
            status,
            Some(
                -9807
                    | -9808
                    | -9812
                    | -9813
                    | -9814
                    | -9815
                    | -9843
                    | -67843
                    | -67818
                    | -67819
                    | -67901 // errSecCertificateValidityPeriodTooLong
                    | -67602
            )
        )
    }
    #[cfg(not(any(windows, target_vendor = "apple")))]
    {
        error.to_string().contains("certificate verify failed")
    }
}

fn connector(compare_leaf: bool, _alpn: bool) -> Result<TlsConnector, HttpError> {
    let mut b = TlsConnector::builder();
    #[cfg(test)]
    b.add_root_certificate(Certificate::from_pem(super::TEST_ROOT_PEM).unwrap());
    #[cfg(feature = "net-h2")]
    if _alpn {
        b.request_alpns(&["h2", "http/1.1"]);
    }
    if compare_leaf {
        b.danger_accept_invalid_certs(true)
            .danger_accept_invalid_hostnames(true);
    }
    b.build()
        .map_err(|e| HttpError::network(format!("TLS setup failed: {e}")))
}

fn presented(leaf: Result<Option<Certificate>, native_tls::Error>) -> Option<DigestBytes> {
    Some(Sha256::digest(leaf.ok()??.to_der().ok()?).into())
}

// native-tls drops the peer on verification failure. A diagnostic handshake to the
// same socket address can only return a digest, never a stream or application data.
fn inspect(host: &str, addr: SocketAddr, cancel: &Cancel, budget: Duration) -> Option<DigestBytes> {
    let budget = budget.min(DIAGNOSTIC_LIMIT);
    if budget.is_zero() || cancel.is_aborted() {
        return None;
    }
    let end = Instant::now() + budget;
    let tcp = TcpStream::connect_timeout(&addr, budget).ok()?;
    // The absolute wait checks cancellation every slice. Keep no duplicate of this socket.
    let s = Polled::new(tcp, cancel.clone(), Wait::Until(end)).ok()?;
    let tls = connector(true, false).ok()?.connect(host, s).ok()?;
    presented(tls.peer_certificate())
}
#[cfg(feature = "net-h2")]
impl Trust {
    pub(super) async fn inspect_async(
        &self,
        host: &str,
        addr: SocketAddr,
        cancel: &Cancel,
        remaining: Duration,
    ) {
        if remaining.is_zero() || cancel.is_aborted() {
            return;
        }
        let probe = tokio::time::timeout(remaining.min(DIAGNOSTIC_LIMIT), async {
            let tcp = tokio::net::TcpStream::connect(addr).await.ok()?;
            let tls = tokio_native_tls::TlsConnector::from(connector(true, true).ok()?)
                .connect(host, tcp)
                .await
                .ok()?;
            presented(tls.get_ref().peer_certificate())
        });
        tokio::select! {
            biased;
            _ = cancel.aborted() => {},
            result = probe => if let Ok(Some(d)) = result { self.refused(cancel, &d); },
        }
    }
}

impl Cancel {
    pub(crate) unsafe fn attach_certificate(&self, g: *mut core::ffi::c_void, obj: u64) {
        use super::super::util::{define, js_string};
        if let Some((origin, fp)) = self.state.certificate.get() {
            define(g, obj, "certificateFingerprint", js_string(g, fp), 0);
            define(g, obj, "certificateOrigin", js_string(g, origin), 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::webapi::cookies::Credentials;
    use crate::webapi::http::{
        cache::CacheMode, send_blocking, stress_tests::spawn_server, Redirect, Request,
    };
    fn get(origin: &str) -> Request {
        Request {
            method: "GET".into(),
            url: format!("{origin}/fast/2"),
            headers: vec![],
            body: None,
            redirect: Redirect::Follow,
            credentials: Credentials::Omit,
            connect_timeout: Duration::from_secs(8),
            io_timeout: Duration::from_secs(8),
            observer: None,
            cache: CacheMode::NoStore,
        }
    }
    #[test]
    fn certificate_pins_only_probe_for_an_interactive_verification_failure() {
        let (port, stats) = spawn_server(true);
        let host = "different.test";
        let trust = Trust::select(&Url::parse("https://different.test").unwrap(), None);
        for interactive in [false, true] {
            let cancel = Cancel {
                diagnose_certificate: interactive,
                ..Default::default()
            };
            let budget = Duration::from_secs(5);
            let tcp = TcpStream::connect(("127.0.0.1", port)).unwrap();
            let socket =
                Polled::new(tcp, cancel.clone(), Wait::Until(Instant::now() + budget)).unwrap();
            let error = trust.connect(host, socket, &cancel, budget).err().unwrap();
            assert_eq!(
                cancel.state.certificate.get().is_some(),
                interactive,
                "{}",
                error.message
            );
            assert!(cancel.state.socket.lock().unwrap().is_none());
        }
        assert_eq!(stats.requests.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn certificate_pins_ignore_protocol_failures() {
        use std::{
            io::{Read, Write},
            net::TcpListener,
        };
        for request in [send_blocking, super::super::send] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let service = std::thread::spawn(move || {
                let (mut first, _) = listener.accept().unwrap();
                let mut hello = [0u8; 4096];
                assert!(first.read(&mut hello).unwrap() > 0);
                first.write_all(&[21, 3, 3, 0, 2, 2, 40]).unwrap();
                listener
            });
            let cancel = Cancel {
                diagnose_certificate: true,
                ..Default::default()
            };
            let result = request(&get(&format!("https://{addr}")), &cancel);
            assert!(matches!(
                result,
                Err(HttpError {
                    kind: super::super::ErrorKind::Network,
                    ..
                })
            ));
            let listener = service.join().unwrap();
            listener.set_nonblocking(true).unwrap();
            assert_eq!(
                listener.accept().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
            assert!(cancel.state.certificate.get().is_none());
        }
    }

    #[test]
    fn certificate_pins_stalled_diagnostic_releases_socket_within_remaining_budget() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let cancel = Cancel::default();
        let start = Instant::now();
        assert!(inspect("localhost", addr, &cancel, Duration::from_millis(100)).is_none());
        assert!(start.elapsed() < Duration::from_secs(1));
        assert!(cancel.state.socket.lock().unwrap().is_none());
        let (mut tcp, _) = listener.accept().unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut tcp, &mut bytes).unwrap();
        // The deadline can expire while the platform constructs its connector.
        assert!(bytes.is_empty() || bytes[0] == 22);
    }

    #[test]
    #[cfg(feature = "net-h2")]
    fn certificate_pins_cancel_during_async_probe() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let cancel = Cancel::default();
            let trust = Trust::select(&Url::parse("https://localhost/").unwrap(), None);
            let probe = trust.inspect_async("localhost", addr, &cancel, Duration::from_secs(5));
            tokio::pin!(probe);
            let (_socket, _) = tokio::select! {
                result = listener.accept() => result.unwrap(),
                _ = &mut probe => panic!("probe ended before connecting"),
            };
            cancel.abort();
            tokio::select! {
                biased;
                _ = &mut probe => {},
                _ = std::future::ready(()) => panic!("probe ignored abort"),
            }
            assert!(cancel.state.certificate.get().is_none());
        });
    }

    #[test]
    fn certificate_pins_blocking_handshake_obeys_deadline_and_abort() {
        use super::super::ErrorKind;
        for abort in [false, true] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let mut req = get(&format!("https://{}", listener.local_addr().unwrap()));
            let cancel = Cancel {
                diagnose_certificate: true,
                ..Default::default()
            };
            if !abort {
                req.connect_timeout = Duration::from_millis(200);
            }
            let start = Instant::now();
            let control = cancel.clone();
            let client =
                std::thread::spawn(move || send_blocking(&req, &control).err().unwrap().kind);
            let (_socket, _) = listener.accept().unwrap();
            if abort {
                cancel.abort();
            }
            let kind = client.join().unwrap();
            assert_eq!(
                kind,
                if abort {
                    ErrorKind::Aborted
                } else {
                    ErrorKind::Network
                }
            );
            assert!(start.elapsed() < Duration::from_secs(2));
            assert!(cancel.state.certificate.get().is_none());
            assert!(cancel.state.socket.lock().unwrap().is_none());
            listener.set_nonblocking(true).unwrap();
            assert_eq!(
                listener.accept().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
        }
    }

    #[test]
    fn certificate_pins_dispatch_isolate_loggers_away_from_the_caller() {
        let policy =
            super::super::NetworkPolicy::new(Some(&["https://example.test/*".into()]), None)
                .unwrap();
        let (sent, received) = std::sync::mpsc::channel();
        policy
            .on_certificate_refused(move |name, fp| {
                let _ = sent.send((std::thread::current().id(), name.to_owned(), fp.to_owned()));
            })
            .unwrap();
        let url = Url::parse("https://example.test/").unwrap();
        let trust = Trust::select(&url, Some(&policy));
        let cancel = Cancel {
            policy: Some(policy),
            ..Default::default()
        };
        trust.refused(&cancel, &[12; 32]);
        let (thread, name, fp) = received.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_ne!(thread, std::thread::current().id());
        assert_eq!(name, trust.origin);
        assert_eq!(fp, hex(&[12; 32]));
        assert!(cancel.state.certificate.get().is_none());
    }

    #[test]
    fn certificate_pins_check_the_blocking_stream_before_a_request() {
        let (port, st) = spawn_server(true);
        let name = format!("https://localhost:{port}");
        let req = get(&name);
        let wrong = "00".repeat(32);
        add_certificate_pin(&name, &wrong).unwrap();
        let cancel = Cancel::default();
        assert!(send_blocking(&req, &cancel).is_err());
        let (_, fp) = cancel.state.certificate.get().unwrap();
        assert_eq!(st.requests.load(std::sync::atomic::Ordering::SeqCst), 0);
        add_certificate_pin(&name, fp).unwrap();
        let mut cached = req.clone();
        cached.cache = CacheMode::OnlyIfCached;
        assert!(send_blocking(&cached, &Cancel::default()).is_err());
        assert!(super::super::send(&cached, &Cancel::default()).is_err());
        assert_eq!(st.requests.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(send_blocking(&req, &Cancel::default()).is_ok());
        remove_certificate_pin(&name, fp).unwrap();
        remove_certificate_pin(&name, &wrong).unwrap();
    }
    #[test]
    fn certificate_pins_bind_only_granted_origins_and_keep_address_restrictions() {
        use crate::webapi::isolate::network::NetworkPolicy;
        let mut policy = NetworkPolicy::new(
            Some(&[
                "https://*.example.com:8443/files/*".into(),
                "https://*/*".into(),
            ]),
            Some(&["wss://chat.test/*".into()]),
        )
        .unwrap();
        let fp = "ae".repeat(32);
        for bad in [
            "http://chat.test",
            "wss://chat.test:81",
            "wss://chat.test/file",
            "https://user@a.example.com:8443",
            "https://a.example.com:8443/?x",
            "https:api.example/path://label",
        ] {
            assert!(
                policy.bind_pins(&[(bad.into(), vec![fp.clone()])]).is_err(),
                "{bad}"
            );
        }
        for bad in [
            "",
            "00",
            &"ab".repeat(31),
            &"+1".repeat(32),
            &"XX".repeat(32),
        ] {
            assert!(digest(bad).is_err())
        }
        policy
            .bind_pins(&[
                ("https://a.example.com:8443".into(), vec![fp.clone()]),
                ("wss://CHAT.test:443".into(), vec![fp.clone()]),
                ("https://127.0.0.1".into(), vec![fp.clone()]),
            ])
            .unwrap();
        assert!(policy.check("https://127.0.0.1/", false).is_err());
        assert!(Trust::select(&Url::parse("wss://chat.test/").unwrap(), Some(&policy)).pinned());
        assert!(!Trust::select(&Url::parse("https://chat.test/").unwrap(), Some(&policy)).pinned());
    }
    #[test]
    fn certificate_pins_override_a_trusted_local_chain() {
        for request in [send_blocking, super::super::send] {
            let (port, stats) = spawn_server(true);
            let name = format!("https://localhost:{port}");
            let req = get(&name);
            request(&req, &Cancel::default()).unwrap();
            let wrong = "00".repeat(32);
            add_certificate_pin(&name, &wrong).unwrap();
            let cancel = Cancel::default();
            assert!(request(&req, &cancel).is_err());
            assert!(cancel.state.certificate.get().is_some());
            assert_eq!(stats.requests.load(std::sync::atomic::Ordering::SeqCst), 1);
            remove_certificate_pin(&name, &wrong).unwrap();
        }
    }

    #[test]
    fn certificate_pins_removal_during_dial_preserves_the_inflight_check() {
        use super::super::stress_tests::{TEST_P12, TEST_P12_PASSWORD};
        for request in [send_blocking, super::super::send] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let name = format!(
                "https://localhost:{}",
                listener.local_addr().unwrap().port()
            );
            let wrong = "00".repeat(32);
            add_certificate_pin(&name, &wrong).unwrap();
            let acceptor = native_tls::TlsAcceptor::new(
                native_tls::Identity::from_pkcs12(TEST_P12, TEST_P12_PASSWORD).unwrap(),
            )
            .unwrap();
            let req = get(&name);
            let client = std::thread::spawn(move || {
                let cancel = Cancel::default();
                assert!(request(&req, &cancel).is_err());
                assert!(cancel.state.certificate.get().is_some());
            });
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(4)))
                .unwrap();
            assert!(remove_certificate_pin(&name, &wrong).unwrap());
            let mut socket = acceptor.accept(stream).unwrap();
            let mut bytes = Vec::new();
            let _ = std::io::Read::read_to_end(&mut socket, &mut bytes);
            assert!(bytes.is_empty());
            client.join().unwrap();
        }
    }
}
