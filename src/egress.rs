//! A loopback-only forward proxy for yt-dlp. Resolve and vet every new target
//! (including redirected requests), then dial the vetted socket address directly.
use std::{
    io::{self, ErrorKind},
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, copy, copy_bidirectional},
    net::{TcpListener, TcpStream, lookup_host},
    task::{JoinHandle, JoinSet},
    time::timeout,
};
use url::{Host, Url};

const MAX_HEADER: u64 = 64 * 1024;
const MAX_BODY: u64 = 8 * 1024 * 1024;
const MAX_CONNECTIONS: usize = 128;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(12);
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(15 * 60);

pub struct Proxy {
    url: String,
    listener: JoinHandle<()>,
}

impl Proxy {
    pub async fn start() -> io::Result<Self> {
        let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let url = format!("http://{}", socket.local_addr()?);
        let listener = tokio::spawn(async move {
            let mut active = JoinSet::new();
            loop {
                tokio::select! {
                    _ = active.join_next(), if !active.is_empty() => {}
                    result = socket.accept(), if active.len() < MAX_CONNECTIONS => match result {
                        Ok((client, _)) => {
                            active.spawn(serve(BufReader::new(client)));
                        }
                        Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
                    }
                }
            }
        });
        Ok(Self { url, listener })
    }

    pub fn url(&self) -> &str {
        &self.url
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        // Dropping the listener's JoinSet also cancels all existing tunnels.
        self.listener.abort();
    }
}

fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(addr) => !matches!(
            addr.octets(),
            [0 | 10 | 127 | 224..=255, ..]
                | [100, 64..=127, ..]
                | [169, 254, ..]
                | [172, 16..=31, ..]
                | [192, 168, ..]
                | [192, 0, 0 | 2, _]
                | [192, 31, 196, _]
                | [192, 52, 193, _]
                | [192, 88, 99, _]
                | [192, 175, 48, _]
                | [198, 18 | 19, ..]
                | [198, 51, 100, _]
                | [203, 0, 113, _]
                | [168, 63, 129, 16] // Azure's host services
        ),
        IpAddr::V6(addr) => {
            // Only native global unicast. This also excludes IPv4-mapped
            // and NAT64 addresses, unique-local, link-local and multicast.
            let parts = addr.segments();
            matches!(parts[0], 0x2000..=0x3fff)
                && !matches!(
                    parts,
                    [0x2001, 0..=0x1ff | 0xdb8, ..]
                        | [0x2002 | 0x3ffe, ..]
                        | [0x3fff, 0..=0xfff, ..]
                        | [0x2620, 0x4f, 0x8000, ..]
                )
        }
    }
}

fn public_name(domain: &str) -> bool {
    let name = domain.strip_suffix('.').unwrap_or(domain);
    name.contains('.')
        && name.len() <= 253
        && name.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && label
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        })
        && ![".localhost", ".local", ".internal", ".home.arpa", ".onion"]
            .iter()
            .any(|suffix| name.ends_with(suffix))
}

fn checked_addresses(addrs: Vec<SocketAddr>) -> io::Result<Vec<SocketAddr>> {
    if addrs.is_empty() {
        return Err(ErrorKind::NotFound.into());
    }
    if addrs.iter().any(|a| !public_ip(a.ip())) {
        return Err(ErrorKind::PermissionDenied.into());
    }
    Ok(addrs)
}

async fn connect(host: Host<String>, port: u16) -> io::Result<TcpStream> {
    let addrs = match host {
        Host::Ipv4(addr) => vec![SocketAddr::new(addr.into(), port)],
        Host::Ipv6(addr) => vec![SocketAddr::new(addr.into(), port)],
        Host::Domain(name) if public_name(&name) => {
            let fqdn = format!("{}.", name.trim_end_matches('.'));
            lookup_host((fqdn.as_str(), port)).await?.collect()
        }
        _ => return Err(ErrorKind::PermissionDenied.into()),
    };
    let addrs = checked_addresses(addrs)?;
    for addr in addrs.into_iter().take(8) {
        if let Ok(Ok(stream)) = timeout(Duration::from_secs(3), TcpStream::connect(addr)).await {
            if stream.local_addr()?.ip() == addr.ip() {
                return Err(ErrorKind::PermissionDenied.into());
            }
            return Ok(stream);
        }
    }
    Err(ErrorKind::ConnectionRefused.into())
}

enum Forward {
    Tunnel,
    Plain { header: Vec<u8>, length: u64 },
}

struct Request {
    host: Host<String>,
    forward: Forward,
}

fn parse_request(head: &[u8]) -> Option<Request> {
    let mut headers = [httparse::EMPTY_HEADER; 128];
    let mut req = httparse::Request::new(&mut headers);
    if req.parse(head).ok()? != httparse::Status::Complete(head.len()) {
        return None;
    }
    let method = req.method?;
    let target = req.path?;
    if method == "CONNECT" {
        let host = target.strip_suffix(":443")?;
        if host.contains(['@', '/', '?', '#', '%', '\\']) {
            return None;
        }
        return Some(Request {
            host: Host::parse(host).ok()?,
            forward: Forward::Tunnel,
        });
    }
    if !matches!(method, "GET" | "HEAD" | "POST" | "OPTIONS") {
        return None;
    }
    let url = Url::parse(target).ok()?;
    if url.scheme() != "http"
        || url.port_or_known_default() != Some(80)
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let host = url.host()?.to_owned();
    let path = &url[url::Position::BeforePath..];
    // Rebuild a single origin-form request, preserving Range and signed query
    // parameters. Close after the response so no second request can bypass us.
    let mut header =
        format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n").into_bytes();
    let mut length = None;
    for h in req.headers {
        match h.name.to_ascii_lowercase().as_str() {
            "host" | "connection" | "keep-alive" | "upgrade" | "te" | "trailer" => continue,
            name if name.starts_with("proxy-") => continue,
            "transfer-encoding" | "expect" => return None,
            "content-length" => {
                if length.is_some() || !h.value.iter().all(u8::is_ascii_digit) {
                    return None;
                }
                let size = std::str::from_utf8(h.value).ok()?.parse::<u64>().ok()?;
                if size > MAX_BODY {
                    return None;
                }
                length = Some(size);
            }
            _ => {}
        }
        header.extend_from_slice(h.name.as_bytes());
        header.extend_from_slice(b": ");
        header.extend_from_slice(h.value);
        header.extend_from_slice(b"\r\n");
    }
    header.extend_from_slice(b"\r\n");
    Some(Request {
        host,
        forward: Forward::Plain {
            header,
            length: length.unwrap_or_default(),
        },
    })
}

async fn read_request(client: &mut BufReader<TcpStream>) -> Option<Request> {
    let mut head = Vec::with_capacity(4096);
    let mut reader = client.take(MAX_HEADER);
    while !head.ends_with(b"\r\n\r\n") {
        if reader.read_until(b'\n', &mut head).await.ok()? == 0 {
            return None;
        }
    }
    parse_request(&head)
}

async fn reject(client: &mut BufReader<TcpStream>, status: &str) -> io::Result<()> {
    let response = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    client.write_all(response.as_bytes()).await
}

async fn serve(mut client: BufReader<TcpStream>) -> io::Result<()> {
    let Ok(Some(req)) = timeout(REQUEST_TIMEOUT, read_request(&mut client)).await else {
        return reject(&mut client, "400 Bad Request").await;
    };
    let port = match req.forward {
        Forward::Tunnel => 443,
        Forward::Plain { .. } => 80,
    };
    let mut remote = match timeout(CONNECT_TIMEOUT, connect(req.host, port)).await {
        Ok(Ok(socket)) => socket,
        Ok(Err(err)) if err.kind() == ErrorKind::PermissionDenied => {
            return reject(&mut client, "403 Forbidden").await;
        }
        _ => return reject(&mut client, "502 Bad Gateway").await,
    };
    timeout(TRANSFER_TIMEOUT, async {
        match req.forward {
            Forward::Tunnel => {
                client
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .await?;
                copy_bidirectional(&mut client, &mut remote).await?;
            }
            Forward::Plain { header, length } => {
                remote.write_all(&header).await?;
                if copy(&mut (&mut client).take(length), &mut remote).await? != length {
                    return Err(ErrorKind::UnexpectedEof.into());
                }
                copy(&mut remote, &mut client).await?;
            }
        }
        Ok(())
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_global_addresses_are_allowed() {
        for ip in [
            "0.0.0.0",
            "10.1.2.3",
            "100.100.100.200",
            "127.1.2.3",
            "169.254.169.254",
            "172.31.0.1",
            "192.168.11.10",
            "192.0.2.10",
            "198.18.11.1",
            "203.0.113.1",
            "224.1.2.3",
            "255.255.255.255",
            "168.63.129.16",
            "::",
            "::1",
            "fc00::1",
            "fe80::1",
            "ff02::1",
            "::ffff:7f00:1",
            "64:ff9b::a00:1",
            "2001:db8::1",
            "2002:7f00:1::",
            "3fff:123::1",
        ] {
            assert!(!public_ip(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["1.1.1.1", "8.8.8.8", "2606:4700:4700::1111", "2a00:1450::1"] {
            assert!(public_ip(ip.parse().unwrap()), "{ip}");
        }
        assert!(!public_name("router"));
        assert!(!public_name("service.local."));
        assert!(public_name("i.ytimg.com"));
    }

    #[test]
    fn a_mixed_dns_answer_is_rejected_in_full() {
        let addresses = ["1.1.1.1:443", "[::1]:443"].map(|s| s.parse().unwrap());
        assert_eq!(
            checked_addresses(addresses.to_vec()).unwrap_err().kind(),
            ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn plain_http_gets_one_fresh_authority_and_no_proxy_credentials() {
        let req = parse_request(
            b"GET http://cdn.example/a%2Fb?sig=%2B&v=1 HTTP/1.1\r\nHost: localhost\r\nProxy-Authorization: Basic xyz\r\nRange: bytes=0-8\r\n\r\n",
        ).unwrap();
        let Forward::Plain { header, length } = req.forward else {
            panic!()
        };
        assert_eq!(length, 0);
        assert_eq!(header, b"GET /a%2Fb?sig=%2B&v=1 HTTP/1.1\r\nHost: cdn.example\r\nConnection: close\r\nRange: bytes=0-8\r\n\r\n");
    }

    #[test]
    fn unsupported_targets_and_ambiguous_bodies_are_rejected() {
        for request in [
            "CONNECT foo.example:22 HTTP/1.1",
            "CONNECT foo.example:443/a HTTP/1.1",
            "GET file:///etc/hosts HTTP/1.1",
            "GET http://user@foo.example/ HTTP/1.1",
            "GET http://foo.example:8080/ HTTP/1.1",
            "POST http://foo.example/ HTTP/1.1\r\nTransfer-Encoding: chunked",
            "POST http://foo.example/ HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 2",
            "POST http://foo.example/ HTTP/1.1\r\nContent-Length: 8388609",
        ] {
            assert!(parse_request(format!("{request}\r\n\r\n").as_bytes()).is_none());
        }
    }

    #[tokio::test]
    async fn proxy_blocks_loopback_and_metadata_before_connecting() {
        let proxy = Proxy::start().await.unwrap();
        for request in [
            "CONNECT 127.0.0.1:443 HTTP/1.0",
            "CONNECT [::1]:443 HTTP/1.1",
            "CONNECT 2130706433:443 HTTP/1.1",
            "GET http://0x7f000001/ HTTP/1.1",
            "GET http://169.254.169.254/latest/ HTTP/1.1",
        ] {
            let mut socket = TcpStream::connect(proxy.url().strip_prefix("http://").unwrap())
                .await
                .unwrap();
            socket
                .write_all(format!("{request}\r\n\r\n").as_bytes())
                .await
                .unwrap();
            let mut reply = String::new();
            socket.read_to_string(&mut reply).await.unwrap();
            assert!(reply.starts_with("HTTP/1.1 403"), "{reply}");
        }
    }
}
