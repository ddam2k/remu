use super::*;
use crate::ingress::{Stream, TUNNEL, tls_client, upgraded};
use axum::{
    body::Body,
    http::{Request, Response, Uri, Version, header, uri::Authority},
};
use hyper::{
    body::Incoming,
    client::conn::{http1, http2},
    service::service_fn,
};
use hyper_util::{
    rt::{TokioExecutor, TokioIo, TokioTimer},
    server::conn::auto,
};
use rustls::{
    ClientConfig, ServerConfig, pki_types::ServerName, server::ResolvesServerCertUsingSni,
};
use std::{
    convert::Infallible,
    io,
    pin::Pin,
    sync::{OnceLock, atomic::Ordering},
    task::{Context as TaskContext, Poll},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpStream,
};
use tokio_rustls::{TlsAcceptor, TlsConnector};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);

pub(super) struct Port {
    acceptor: Option<TlsAcceptor>,
    routes: Vec<Arc<Route>>,
}

struct Route {
    rule: Rule,
    targets: Vec<Backend>,
    wait: Duration,
    cursor: AtomicUsize,
    traffic: Option<Arc<GroupTraffic>>,
    tls: Option<Arc<ClientConfig>>,
}

impl Port {
    pub(super) fn new(
        routes: &[Resolved],
        groups: &HashMap<String, Arc<GroupTraffic>>,
    ) -> Result<Self> {
        let mut certs = ResolvesServerCertUsingSni::new();
        let mut domains = HashSet::new();
        let encrypted = routes[0].cert.is_some();
        let mut active = Vec::with_capacity(routes.len());
        for entry in routes {
            let rule = &entry.rule;
            ensure!(
                entry.cert.is_some() == encrypted,
                "ingress port mixes HTTP and HTTPS"
            );
            if let Some(cert) = &entry.cert
                && domains.insert(rule.domain.as_str())
            {
                certs.add(
                    &rule.domain,
                    crate::ingress::signing_key(&cert.pem, &cert.key)?,
                )?;
            }
            let tls = match rule.backend_protocol {
                Protocol::Https => Some(&[b"h2".as_slice(), b"http/1.1".as_slice()][..]),
                Protocol::WebsocketTls => Some(&[b"http/1.1".as_slice()][..]),
                Protocol::Grpcs => Some(&[b"h2".as_slice()][..]),
                _ => None,
            };
            active.push(Arc::new(Route {
                rule: rule.clone(),
                targets: entry.targets.clone(),
                wait: entry.wait,
                cursor: AtomicUsize::new(0),
                traffic: match &rule.target {
                    Target::ServiceGroup { name } => groups.get(name).cloned(),
                    Target::Vm { .. } => None,
                },
                tls: tls
                    .map(|alpn| tls_client(alpn, rule.backend_ca_pem.as_deref()))
                    .transpose()?
                    .map(Arc::new),
            }));
        }
        active.sort_by_key(|route| std::cmp::Reverse(route.rule.path.len()));
        let acceptor = if encrypted {
            let mut server = ServerConfig::builder_with_provider(
                rustls::crypto::aws_lc_rs::default_provider().into(),
            )
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(certs));
            server.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
            Some(TlsAcceptor::from(Arc::new(server)))
        } else {
            None
        };
        Ok(Self {
            acceptor,
            routes: active,
        })
    }

    fn route(&self, domain: &str, path: &str) -> Option<Arc<Route>> {
        self.routes
            .iter()
            .find(|route| route.rule.domain == domain && path_matches(path, &route.rule.path))
            .cloned()
    }
}

fn path_matches(path: &str, prefix: &str) -> bool {
    prefix == "/"
        || path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'))
}

pub(super) async fn serve(listener: TcpListener, config: watch::Receiver<Option<Arc<Port>>>) {
    let connections = Arc::new(tokio::sync::Semaphore::new(4096));
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
        };
        let Ok(permit) = connections.clone().try_acquire_owned() else {
            continue;
        };
        let acceptor = config
            .borrow()
            .as_ref()
            .and_then(|port| port.acceptor.clone());
        let config = config.clone();
        tokio::spawn(async move {
            let permit = Arc::new(permit);
            let _ = stream.set_nodelay(true);
            let (stream, sni): (Stream, Option<String>) = if let Some(acceptor) = acceptor {
                let Ok(Ok(stream)) =
                    tokio::time::timeout(CONNECT_TIMEOUT, acceptor.accept(stream)).await
                else {
                    return;
                };
                let name = stream.get_ref().1.server_name().and_then(normalize_domain);
                let Some(name) = name else { return };
                (Box::new(stream), Some(name))
            } else {
                (Box::new(stream), None)
            };
            let sni = Arc::new(sni);
            let service = service_fn(move |request| {
                let config = config.clone();
                let sni = sni.clone();
                let permit = permit.clone();
                async move {
                    Ok::<_, Infallible>(handle(request, peer, sni.as_deref(), config, permit).await)
                }
            });
            let mut server = auto::Builder::new(TokioExecutor::new());
            server
                .http1()
                .timer(TokioTimer::new())
                .header_read_timeout(Duration::from_secs(15));
            server
                .http2()
                .timer(TokioTimer::new())
                .keep_alive_interval(Duration::from_secs(60));
            let _ = server
                .serve_connection_with_upgrades(TokioIo::new(stream), service)
                .await;
        });
    }
}

fn authority(request: &Request<Incoming>) -> Option<Authority> {
    let mut hosts = request.headers().get_all(header::HOST).iter();
    let host = hosts
        .next()
        .map(|value| value.to_str().ok()?.parse::<Authority>().ok());
    if hosts.next().is_some() || matches!(host, Some(None)) {
        return None;
    }
    let host = host.flatten();
    let authority = request
        .uri()
        .authority()
        .cloned()
        .or_else(|| host.clone())?;
    if authority.as_str().contains('@')
        || host
            .as_ref()
            .is_some_and(|host| !host.as_str().eq_ignore_ascii_case(authority.as_str()))
    {
        return None;
    }
    Some(authority)
}

fn matched(
    config: &watch::Receiver<Option<Arc<Port>>>,
    domain: &str,
    path: &str,
    tls: bool,
) -> Option<Arc<Route>> {
    config
        .borrow()
        .as_ref()
        .filter(|port| port.acceptor.is_some() == tls)?
        .route(domain, path)
}

fn status(code: StatusCode, message: &'static str) -> Response<Body> {
    Response::builder()
        .status(code)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Body::from(message))
        .unwrap()
}

async fn handle(
    mut request: Request<Incoming>,
    peer: SocketAddr,
    sni: Option<&str>,
    mut config: watch::Receiver<Option<Arc<Port>>>,
    permit: Arc<tokio::sync::OwnedSemaphorePermit>,
) -> Response<Body> {
    let Some(authority) = authority(&request) else {
        return status(StatusCode::BAD_REQUEST, "Invalid Host");
    };
    let domain = normalize_domain(authority.host());
    let Some(domain) = domain else {
        return status(StatusCode::NOT_FOUND, "Ingress domain not found");
    };
    if sni.is_some_and(|sni| sni != domain) {
        return status(
            StatusCode::MISDIRECTED_REQUEST,
            "Host does not match TLS server name",
        );
    }
    let path = request.uri().path().to_owned();
    let lower = path.to_ascii_lowercase();
    if !path.starts_with('/')
        || path.contains('\\')
        || path.split('/').any(|segment| matches!(segment, "." | ".."))
        || ["%2e", "%2f", "%5c", "%00"]
            .iter()
            .any(|entry| lower.contains(entry))
    {
        return status(StatusCode::BAD_REQUEST, "Invalid ingress path");
    }
    let tls = sni.is_some();
    let Some(mut route) = matched(&config, &domain, &path, tls) else {
        return status(StatusCode::NOT_FOUND, "Ingress route not found");
    };
    let version = request.version();
    if request.method() == Method::CONNECT {
        return status(StatusCode::METHOD_NOT_ALLOWED, "CONNECT is unsupported");
    }
    let websocket = version == Version::HTTP_11
        && request.method() == Method::GET
        && upgraded(request.headers(), "websocket");
    if request.headers().contains_key(header::UPGRADE) && !websocket {
        return status(StatusCode::BAD_REQUEST, "Unsupported upgrade");
    }
    if matches!(
        route.rule.backend_protocol,
        Protocol::Grpc | Protocol::Grpcs
    ) && version != Version::HTTP_2
    {
        return status(StatusCode::BAD_REQUEST, "gRPC requires HTTP/2");
    }
    let mut traffic = route
        .traffic
        .as_ref()
        .map(|group| group.request(route.targets.is_empty()));
    if route.targets.is_empty() && traffic.is_some() {
        let wait = route.wait;
        let found = tokio::time::timeout(wait, async {
            loop {
                let next = matched(&config, &domain, &path, tls)?;
                if next.rule != route.rule {
                    return None;
                }
                if !next.targets.is_empty() {
                    return Some(next);
                }
                config.changed().await.ok()?;
            }
        })
        .await
        .ok()
        .flatten();
        if let Some(next) = found {
            route = next;
        }
    }
    if route.targets.is_empty() {
        return status(StatusCode::SERVICE_UNAVAILABLE, "No ready ingress backend");
    }
    let connect = tokio::time::timeout(CONNECT_TIMEOUT, async {
        let start = route.cursor.fetch_add(1, Ordering::Relaxed) % route.targets.len();
        for backend in route
            .targets
            .iter()
            .cycle()
            .skip(start)
            .take(route.targets.len())
        {
            let attempt = tokio::time::timeout(Duration::from_secs(4), async {
                let stream = connect_tunnel(backend).await?;
                let mut guard = traffic.take();
                if let Some(guard) = &mut guard {
                    guard.connect(&backend.vm);
                }
                let stream = ActiveTunnel {
                    stream,
                    _traffic: guard,
                };
                connect_backend(&route, stream, websocket).await
            })
            .await;
            if let Ok(Ok(upstream)) = attempt {
                return Some(upstream);
            }
            if traffic.is_none()
                && let Some(group) = &route.traffic
            {
                traffic = Some(group.pending());
            }
        }
        None
    })
    .await
    .ok()
    .flatten();
    let Some(mut upstream) = connect else {
        return status(StatusCode::BAD_GATEWAY, "Ingress backend connection failed");
    };

    let upgrade = websocket.then(|| hyper::upgrade::on(&mut request));
    let (mut parts, body) = request.into_parts();
    let path = parts.uri.path_and_query().cloned().unwrap();
    let h2 = matches!(upstream, Upstream::H2(_));
    if h2 {
        parts.uri = Uri::builder()
            .scheme(if route.tls.is_some() { "https" } else { "http" })
            .authority(authority.clone())
            .path_and_query(path)
            .build()
            .unwrap();
        parts.version = Version::HTTP_2;
    } else {
        parts.uri = Uri::builder().path_and_query(path).build().unwrap();
        parts.version = Version::HTTP_11;
    }
    clean_headers(&mut parts.headers, websocket, true);
    parts
        .headers
        .insert(header::HOST, authority.as_str().parse().unwrap());
    parts.headers.remove("forwarded");
    for name in [
        "x-forwarded-for",
        "x-forwarded-host",
        "x-forwarded-proto",
        "x-forwarded-port",
    ] {
        parts.headers.remove(name);
    }
    parts
        .headers
        .insert("x-forwarded-for", peer.ip().to_string().parse().unwrap());
    parts
        .headers
        .insert("x-forwarded-host", authority.as_str().parse().unwrap());
    parts.headers.insert(
        "x-forwarded-proto",
        if tls { "https" } else { "http" }.parse().unwrap(),
    );
    parts.headers.insert(
        "x-forwarded-port",
        route.rule.external_port.to_string().parse().unwrap(),
    );
    let request = Request::from_parts(parts, Body::new(body));
    let response = match &mut upstream {
        Upstream::H1(sender) => sender.send_request(request).await,
        Upstream::H2(sender) => sender.send_request(request).await,
    };
    let Ok(mut response) = response else {
        return status(StatusCode::BAD_GATEWAY, "Ingress backend request failed");
    };
    let switching = response.status() == StatusCode::SWITCHING_PROTOCOLS;
    if switching {
        let Some(client) = upgrade.filter(|_| upgraded(response.headers(), "websocket")) else {
            return status(StatusCode::BAD_GATEWAY, "Invalid backend upgrade");
        };
        let backend = hyper::upgrade::on(&mut response);
        tokio::spawn(async move {
            let _permit = permit;
            if let Ok((client, backend)) = tokio::try_join!(client, backend) {
                let _ = tokio::io::copy_bidirectional(
                    &mut TokioIo::new(client),
                    &mut TokioIo::new(backend),
                )
                .await;
            }
        });
    }
    clean_headers(response.headers_mut(), switching, false);
    *response.version_mut() = version;
    response.map(Body::new)
}

fn clean_headers(headers: &mut HeaderMap, websocket: bool, request: bool) {
    let trailers = request && crate::ingress::has_token(headers, header::TE, "trailers");
    let named: Vec<_> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|text| text.split(','))
        .filter_map(|name| header::HeaderName::from_bytes(name.trim().as_bytes()).ok())
        .collect();
    for name in named {
        headers.remove(name);
    }
    for name in [
        "connection",
        "keep-alive",
        "proxy-connection",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "transfer-encoding",
        "upgrade",
    ] {
        headers.remove(name);
    }
    if trailers {
        headers.insert(header::TE, "trailers".parse().unwrap());
    }
    if websocket {
        headers.insert(header::CONNECTION, "upgrade".parse().unwrap());
        headers.insert(header::UPGRADE, "websocket".parse().unwrap());
    }
}

async fn connect_tunnel(backend: &Backend) -> Result<Stream> {
    static NODE_TLS: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    let url: Uri = backend.url.parse()?;
    let addr = url.authority().context("missing node address")?;
    let host = addr.host().trim_matches(['[', ']']);
    let tls = url.scheme_str() == Some("https");
    let stream =
        TcpStream::connect((host, addr.port_u16().unwrap_or(if tls { 443 } else { 80 }))).await?;
    stream.set_nodelay(true)?;
    let stream: Stream = if tls {
        let config = NODE_TLS.get_or_init(|| Arc::new(tls_client(&[b"http/1.1"], None).unwrap()));
        let name = ServerName::try_from(host.to_owned())?;
        Box::new(
            TlsConnector::from(config.clone())
                .connect(name, stream)
                .await?,
        )
    } else {
        Box::new(stream)
    };
    let (mut sender, connection) = http1::handshake(TokioIo::new(stream)).await?;
    tokio::spawn(connection.with_upgrades());
    let mut response = sender
        .send_request(
            Request::builder()
                .uri(format!("/v1/node/vms/{}/tcp/{}", backend.vm, backend.port))
                .header(header::HOST, addr.as_str())
                .header(header::AUTHORIZATION, format!("Bearer {}", backend.token))
                .header(header::CONNECTION, "upgrade")
                .header(header::UPGRADE, TUNNEL)
                .header(INSTANCE_HEADER, &backend.instance)
                .body(Body::empty())?,
        )
        .await?;
    ensure!(
        response.status() == StatusCode::SWITCHING_PROTOCOLS
            && upgraded(response.headers(), TUNNEL),
        "node rejected ingress tunnel"
    );
    Ok(Box::new(TokioIo::new(
        hyper::upgrade::on(&mut response).await?,
    )))
}

enum Upstream {
    H1(http1::SendRequest<Body>),
    H2(http2::SendRequest<Body>),
}

async fn connect_backend(route: &Route, stream: ActiveTunnel, websocket: bool) -> Result<Upstream> {
    let proto = route.rule.backend_protocol;
    let mut h2 = proto == Protocol::Grpc;
    let stream: Stream = if let Some(tls) = &route.tls {
        let name = route
            .rule
            .backend_tls_name
            .as_ref()
            .unwrap_or(&route.rule.domain);
        let tls = if websocket {
            let mut config = (**tls).clone();
            config.alpn_protocols = vec![b"http/1.1".to_vec()];
            Arc::new(config)
        } else {
            tls.clone()
        };
        let stream = TlsConnector::from(tls)
            .connect(ServerName::try_from(name.clone())?, stream)
            .await?;
        h2 = stream.get_ref().1.alpn_protocol() == Some(b"h2");
        ensure!(
            proto != Protocol::Grpcs || h2,
            "gRPC backend did not negotiate HTTP/2"
        );
        Box::new(stream)
    } else {
        Box::new(stream)
    };
    ensure!(!websocket || !h2, "WebSocket backend requires HTTP/1.1");
    let io = TokioIo::new(stream);
    if h2 {
        let (sender, connection) = http2::handshake(TokioExecutor::new(), io).await?;
        tokio::spawn(connection);
        Ok(Upstream::H2(sender))
    } else {
        let (sender, connection) = http1::handshake(io).await?;
        tokio::spawn(connection.with_upgrades());
        Ok(Upstream::H1(sender))
    }
}

struct ActiveTunnel {
    stream: Stream,
    _traffic: Option<TrafficGuard>,
}

impl AsyncRead for ActiveTunnel {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for ActiveTunnel {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyper::body::{Body as HttpBody, Frame};

    struct GrpcReply(VecDeque<Frame<Bytes>>);

    impl HttpBody for GrpcReply {
        type Data = Bytes;
        type Error = Infallible;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            _: &mut TaskContext<'_>,
        ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
            Poll::Ready(self.0.pop_front().map(Ok))
        }
    }

    #[tokio::test]
    async fn grpc_proxy_preserves_response_trailers() -> Result<()> {
        let node = TcpListener::bind("127.0.0.1:0").await?;
        let node_addr = node.local_addr()?;
        tokio::spawn(async move {
            let (stream, _) = node.accept().await.unwrap();
            let tunnel = service_fn(|mut request: Request<Incoming>| async move {
                assert!(upgraded(request.headers(), TUNNEL));
                let upgrade = hyper::upgrade::on(&mut request);
                tokio::spawn(async move {
                    let stream = upgrade.await.unwrap();
                    let backend = service_fn(|request: Request<Incoming>| async move {
                        assert_eq!(request.uri().path(), "/example.Service/Method");
                        assert_eq!(request.headers()[header::TE], "trailers");
                        let mut trailers = HeaderMap::new();
                        trailers.insert("grpc-status", "0".parse().unwrap());
                        let frames = [
                            Frame::data(Bytes::from_static(b"\0\0\0\0\x01a")),
                            Frame::trailers(trailers),
                        ];
                        Ok::<_, Infallible>(
                            Response::builder()
                                .header(header::CONTENT_TYPE, "application/grpc")
                                .body(Body::new(GrpcReply(frames.into())))
                                .unwrap(),
                        )
                    });
                    let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                        .serve_connection(stream, backend)
                        .await;
                });
                Ok::<_, Infallible>(
                    Response::builder()
                        .status(StatusCode::SWITCHING_PROTOCOLS)
                        .header(header::CONNECTION, "upgrade")
                        .header(header::UPGRADE, TUNNEL)
                        .body(Body::empty())
                        .unwrap(),
                )
            });
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(stream), tunnel)
                .with_upgrades()
                .await;
        });
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let vm = "vm-0123456789abcdef0123456789abcdef".to_owned();
        let rules = [Resolved {
            rule: Rule {
                name: "grpc".into(),
                domain: "ingress.test".into(),
                external_port: addr.port(),
                path: "/example.Service".into(),
                certificate: None,
                backend_protocol: Protocol::Grpc,
                backend_tls_name: None,
                backend_ca_pem: None,
                target: Target::Vm {
                    id: vm.clone(),
                    port: 50051,
                },
            },
            targets: vec![Backend {
                url: format!("http://{node_addr}"),
                vm,
                port: 50051,
                instance: "node-instance".into(),
                token: "test".into(),
            }],
            cert: None,
            wait: Duration::ZERO,
        }];
        let (_config, receiver) =
            watch::channel(Some(Arc::new(Port::new(&rules, &HashMap::new())?)));
        tokio::spawn(serve(listener, receiver));
        tokio::time::timeout(Duration::from_secs(5), async {
            let stream = TokioIo::new(TcpStream::connect(addr).await?);
            let (mut client, connection) = http2::handshake(TokioExecutor::new(), stream).await?;
            tokio::spawn(connection);
            let request = Request::post("http://ingress.test/example.Service/Method")
                .header(header::CONTENT_TYPE, "application/grpc")
                .header(header::TE, "trailers")
                .body(Body::empty())?;
            let mut response = client.send_request(request).await?;
            assert_eq!(response.status(), StatusCode::OK);
            let mut body = Pin::new(response.body_mut());
            let data = std::future::poll_fn(|cx| body.as_mut().poll_frame(cx))
                .await
                .unwrap()?;
            assert_eq!(
                data.into_data().unwrap(),
                Bytes::from_static(b"\0\0\0\0\x01a")
            );
            let trailers = std::future::poll_fn(|cx| body.as_mut().poll_frame(cx))
                .await
                .unwrap()?;
            assert_eq!(trailers.into_trailers().unwrap()["grpc-status"], "0");
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(())
    }
}
