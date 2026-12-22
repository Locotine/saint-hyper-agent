//! How a sandboxed scanner reaches the outside (TypeScript `cyberSecurity/scanners/egress.ts` and
//! `scannerEgressProxy.ts`): a loopback proxy that lets it reach only its own vulnerability
//! database, or a bridge to the one localhost port of the app under test. Neither learns
//! anything about the project.

use std::collections::BTreeSet;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

const MAX_REQUEST_HEAD: usize = 64 * 1024;
const HEAD_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Whether an address is on the public internet (TypeScript `isPublicIpAddress`).
fn is_public(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !(ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || ip.is_documentation()
                || a == 0
                || a >= 224
                || (a == 100 && (64..128).contains(&b))
                || (a == 192 && b == 0 && c == 0)
                || (a == 198 && (b == 18 || b == 19)))
        }
        IpAddr::V6(ip) => {
            let s = ip.segments();
            !(ip.is_unspecified()
                || ip.is_loopback()
                || ip.is_multicast()
                || ip.to_ipv4_mapped().is_some()
                || s[..6] == [0x64, 0xff9b, 0, 0, 0, 0]
                || s[..4] == [0x100, 0, 0, 0]
                || s[..2] == [0x2001, 0xdb8]
                || (s[0] == 0x2001 && (s[1] & 0xfff0) == 0x10)
                || (s[0] & 0xfe00) == 0xfc00
                || (s[0] & 0xffc0) == 0xfe80)
        }
    }
}

struct Policy {
    allowed: Vec<String>,
    refused: Mutex<BTreeSet<String>>,
    /// Tests only: forward allowed names to this address instead of resolving them.
    upstream: Option<SocketAddr>,
}

impl Policy {
    fn refuse(&self, host: &str) {
        self.refused.lock().unwrap().insert(host.to_string());
    }

    /// Connects to an allowed host at an address checked first, so a name cannot be pointed at
    /// this machine or its network.
    async fn connect(&self, host: &str, port: u16) -> Result<TcpStream, String> {
        let reply = |status: &str, text: String| {
            format!(
                "HTTP/1.1 {status}\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{text}",
                text.len()
            )
        };
        if !self.allowed.iter().any(|allowed| allowed == host) {
            self.refuse(host);
            return Err(reply(
                "403 Forbidden",
                format!("Saint egress: {host} is not allowed.\n"),
            ));
        }
        let addresses: Vec<SocketAddr> = match self.upstream {
            Some(address) => vec![address],
            None => match tokio::net::lookup_host((host, port)).await {
                Ok(found) => found.collect(),
                Err(_) => Vec::new(),
            },
        };
        if self.upstream.is_none() && addresses.iter().any(|a| !is_public(a.ip())) {
            self.refuse(host);
            return Err(reply(
                "403 Forbidden",
                format!("Saint egress: {host} resolved to a blocked address.\n"),
            ));
        }
        for address in addresses {
            let connecting = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(address));
            if let Ok(Ok(stream)) = connecting.await {
                return Ok(stream);
            }
        }
        Err(reply(
            "502 Bad Gateway",
            format!("Saint egress: could not reach {host}.\n"),
        ))
    }
}

/// `host:port` of a CONNECT request.
fn parse_authority(authority: &str) -> Option<(String, u16)> {
    let url = reqwest::Url::parse(&format!("http://{authority}")).ok()?;
    let plain = url.path() == "/"
        && url.query().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && !authority.contains(['/', '?', '#', '@']);
    let port = authority.rsplit_once(':')?.1.parse().ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    (plain && port > 0).then_some((host, port))
}

/// The head of a forwarded plain HTTP request. The connection closes after it, so no later
/// request can slip through to the same host unchecked.
fn forwarded_head(method: &str, url: &reqwest::Url, headers: &[&str]) -> String {
    let path = match url.query() {
        Some(query) => format!("{}?{query}", url.path()),
        None => url.path().to_string(),
    };
    let host = match url.port() {
        Some(port) => format!("{}:{port}", url.host_str().unwrap_or_default()),
        None => url.host_str().unwrap_or_default().to_string(),
    };
    let mut head = format!("{method} {path} HTTP/1.1\r\nhost: {host}\r\nconnection: close\r\n");
    for header in headers {
        let name = header.split(':').next().unwrap_or_default().trim();
        let dropped = [
            "host",
            "connection",
            "keep-alive",
            "proxy-connection",
            "proxy-authorization",
        ];
        if !dropped.iter().any(|other| name.eq_ignore_ascii_case(other)) {
            head.push_str(header);
            head.push_str("\r\n");
        }
    }
    head.push_str("\r\n");
    head
}

async fn read_head(client: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    let mut buffer = Vec::new();
    loop {
        if let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            let rest = buffer.split_off(end + 4);
            buffer.truncate(end);
            return Some((String::from_utf8(buffer).ok()?, rest));
        }
        if buffer.len() > MAX_REQUEST_HEAD || client.read_buf(&mut buffer).await.ok()? == 0 {
            return None;
        }
    }
}

async fn serve(mut client: TcpStream, policy: Arc<Policy>) -> std::io::Result<()> {
    const BAD_REQUEST: &[u8] = b"HTTP/1.1 400 Bad Request\r\nconnection: close\r\n\r\n";
    let head = tokio::time::timeout(HEAD_TIMEOUT, read_head(&mut client)).await;
    let Ok(Some((head, rest))) = head else {
        return client.write_all(BAD_REQUEST).await;
    };
    let mut lines = head.split("\r\n");
    let mut request = lines.next().unwrap_or_default().split(' ');
    let (method, target) = (
        request.next().unwrap_or_default(),
        request.next().unwrap_or_default(),
    );
    let (host, port, forwarded) = if method == "CONNECT" {
        let Some((host, port)) = parse_authority(target) else {
            return client.write_all(BAD_REQUEST).await;
        };
        (host, port, None)
    } else {
        let url = reqwest::Url::parse(target)
            .ok()
            .filter(|url| url.scheme() == "http" && url.host_str().is_some());
        let Some(url) = url else {
            return client.write_all(BAD_REQUEST).await;
        };
        let headers: Vec<&str> = lines.collect();
        (
            url.host_str().unwrap_or_default().to_ascii_lowercase(),
            url.port_or_known_default().unwrap_or(80),
            Some(forwarded_head(method, &url, &headers)),
        )
    };
    let mut upstream = match policy.connect(&host, port).await {
        Ok(upstream) => upstream,
        Err(reply) => return client.write_all(reply.as_bytes()).await,
    };
    match forwarded {
        Some(head) => upstream.write_all(head.as_bytes()).await?,
        None => {
            client
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await?;
        }
    }
    upstream.write_all(&rest).await?;
    tokio::io::copy_bidirectional(&mut client, &mut upstream).await?;
    Ok(())
}

/// Stops its task, and every connection the task started, when dropped.
struct Running(JoinHandle<()>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Loopback port `port` inside the sandbox, carried over the Unix socket at `socket`.
pub(super) struct Bridge {
    pub port: u16,
    pub socket: PathBuf,
    folder: PathBuf,
    _server: Running,
}

impl Drop for Bridge {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.folder);
    }
}

/// Makes one host address reachable inside a bwrap sandbox, which has no network of its own, and
/// nothing else.
#[cfg(unix)]
fn open_bridge(target: SocketAddr) -> std::io::Result<Bridge> {
    // A short folder name keeps the socket within the path limit.
    let folder = std::env::temp_dir().join(format!(
        "saint-cs-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..12]
    ));
    let builder = &mut std::fs::DirBuilder::new();
    std::os::unix::fs::DirBuilderExt::mode(builder, 0o700).create(&folder)?;
    let socket = folder.join("out.sock");
    let listener = match tokio::net::UnixListener::bind(&socket) {
        Ok(listener) => listener,
        Err(error) => {
            let _ = std::fs::remove_dir_all(&folder);
            return Err(error);
        }
    };
    let server = tokio::spawn(async move {
        let mut connections = tokio::task::JoinSet::new();
        while let Ok((mut client, _)) = listener.accept().await {
            while connections.try_join_next().is_some() {}
            connections.spawn(async move {
                if let Ok(mut upstream) = TcpStream::connect(target).await {
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                }
            });
        }
    });
    Ok(Bridge {
        port: target.port(),
        socket,
        folder,
        _server: Running(server),
    })
}

#[cfg(not(unix))]
fn open_bridge(_target: SocketAddr) -> std::io::Result<Bridge> {
    Err(std::io::Error::other("No sandbox on this platform."))
}

/// What one scanner run may reach.
pub(super) struct Egress {
    /// The loopback port the scanner connects to.
    pub port: u16,
    pub env: Vec<(&'static str, String)>,
    pub bridge: Option<Bridge>,
    policy: Option<Arc<Policy>>,
    _proxy: Option<Running>,
}

impl Egress {
    /// Hosts the scanner asked for and was refused.
    pub fn refused(&self) -> Vec<String> {
        self.policy.as_ref().map_or_else(Vec::new, |policy| {
            policy.refused.lock().unwrap().iter().cloned().collect()
        })
    }

    /// The one port of the app under test. `bridged` when the sandbox has no network of its own.
    pub fn to_app(target: SocketAddr, bridged: bool) -> std::io::Result<Self> {
        Ok(Self {
            port: target.port(),
            env: Vec::new(),
            bridge: bridged.then(|| open_bridge(target)).transpose()?,
            policy: None,
            _proxy: None,
        })
    }

    /// A proxy that lets the scanner reach `allowed` and nothing else.
    pub async fn to_hosts(allowed: &[&str], bridged: bool) -> std::io::Result<Self> {
        Self::proxy(allowed, None, bridged).await
    }

    async fn proxy(
        allowed: &[&str],
        upstream: Option<SocketAddr>,
        bridged: bool,
    ) -> std::io::Result<Self> {
        let policy = Arc::new(Policy {
            allowed: allowed.iter().map(|host| (*host).to_string()).collect(),
            refused: Mutex::default(),
            upstream,
        });
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let shared = policy.clone();
        let proxy = Running(tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            while let Ok((client, _)) = listener.accept().await {
                while connections.try_join_next().is_some() {}
                connections.spawn(serve(client, shared.clone()));
            }
        }));
        let url = format!("http://{address}");
        let local = "localhost,127.0.0.1,::1".to_string();
        Ok(Self {
            port: address.port(),
            env: vec![
                ("HTTPS_PROXY", url.clone()),
                ("HTTP_PROXY", url.clone()),
                ("https_proxy", url.clone()),
                ("http_proxy", url),
                ("NO_PROXY", local.clone()),
                ("no_proxy", local),
            ],
            bridge: bridged.then(|| open_bridge(address)).transpose()?,
            policy: Some(policy),
            _proxy: Some(proxy),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn ask(port: u16, request: &str) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).await.unwrap();
        reply
    }

    /// Answers one request per connection with the request itself.
    async fn echo() -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                if let Some((head, _)) = read_head(&mut socket).await {
                    let _ = socket
                        .write_all(format!("HTTP/1.1 200 OK\r\n\r\n{head}").as_bytes())
                        .await;
                }
            }
        });
        address
    }

    #[tokio::test]
    async fn reaches_only_its_own_hosts() {
        let upstream = echo().await;
        let egress = Egress::proxy(&["osv.dev"], Some(upstream), false)
            .await
            .unwrap();
        let tunnel = ask(
            egress.port,
            "CONNECT osv.dev:443 HTTP/1.1\r\n\r\nGET / HTTP/1.1\r\n\r\n",
        )
        .await;
        assert!(tunnel.starts_with("HTTP/1.1 200 Connection Established"));
        assert!(tunnel.contains("GET / HTTP/1.1"));

        let plain = ask(
            egress.port,
            "GET http://OSV.dev/v1?q=1 HTTP/1.1\r\nHost: evil.test\r\nProxy-Authorization: x\r\nAccept: a\r\n\r\n",
        )
        .await;
        assert!(plain.contains("GET /v1?q=1 HTTP/1.1\r\nhost: osv.dev"));
        assert!(plain.contains("Accept: a"));
        assert!(!plain.contains("evil.test") && !plain.contains("Proxy-Authorization"));

        for refused in [
            "CONNECT api.anthropic.com:443 HTTP/1.1\r\n\r\n",
            "CONNECT 127.0.0.1:22 HTTP/1.1\r\n\r\n",
            "GET http://osv.dev.evil.test/ HTTP/1.1\r\n\r\n",
        ] {
            let reply = ask(egress.port, refused).await;
            assert!(reply.starts_with("HTTP/1.1 403"), "{refused}");
        }
        for bad in [
            "CONNECT osv.dev HTTP/1.1\r\n\r\n",
            "CONNECT x@osv.dev:443 HTTP/1.1\r\n\r\n",
            "GET / HTTP/1.1\r\n\r\n",
        ] {
            assert!(ask(egress.port, bad).await.starts_with("HTTP/1.1 400"));
        }
        assert_eq!(
            egress.refused(),
            ["127.0.0.1", "api.anthropic.com", "osv.dev.evil.test"]
        );
    }

    #[tokio::test]
    async fn an_allowed_name_that_points_at_this_machine_is_blocked() {
        let egress = Egress::to_hosts(&["localhost"], false).await.unwrap();
        let reply = ask(egress.port, "CONNECT localhost:80 HTTP/1.1\r\n\r\n").await;
        assert!(reply.contains("resolved to a blocked address"));
        assert_eq!(egress.refused(), ["localhost"]);
        let port = egress.port;
        drop(egress);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(TcpStream::connect(("127.0.0.1", port)).await.is_err());
    }

    #[test]
    fn knows_public_addresses() {
        for (address, public) in [
            ("8.8.8.8", true),
            ("2606:4700::1", true),
            ("10.0.0.1", false),
            ("100.64.0.1", false),
            ("169.254.169.254", false),
            ("198.18.0.1", false),
            ("224.0.0.1", false),
            ("::1", false),
            ("::ffff:8.8.8.8", false),
            ("fd00::1", false),
            ("fe80::1", false),
            ("64:ff9b::7f00:1", false),
        ] {
            assert_eq!(is_public(address.parse().unwrap()), public, "{address}");
        }
    }
}
