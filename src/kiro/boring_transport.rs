use std::pin::Pin;
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use base64::Engine;
use boring::ssl::{SslConnector, SslMethod};
use bytes::Bytes;
use futures::StreamExt;
use http_body_util::{BodyStream, Full};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{Instant, timeout, timeout_at};

use crate::http_client::ProxyConfig;

const TLS12_CIPHERS: &str = "ECDHE-RSA-AES128-GCM-SHA256:ECDHE-ECDSA-AES128-GCM-SHA256:ECDHE-RSA-AES256-GCM-SHA384:ECDHE-ECDSA-AES256-GCM-SHA384:ECDHE-RSA-AES128-SHA256:ECDHE-ECDSA-CHACHA20-POLY1305:ECDHE-RSA-CHACHA20-POLY1305:ECDHE-ECDSA-AES128-SHA:ECDHE-RSA-AES128-SHA:ECDHE-ECDSA-AES256-SHA:ECDHE-RSA-AES256-SHA:AES128-GCM-SHA256:AES256-GCM-SHA384:AES128-SHA:AES256-SHA";
const CURVES: &str = "X25519MLKEM768:X25519:P-256:P-384";
const SIGALGS: &str = "ecdsa_secp256r1_sha256:rsa_pss_rsae_sha256:rsa_pkcs1_sha256:ecdsa_secp384r1_sha384:rsa_pss_rsae_sha384:rsa_pkcs1_sha384:rsa_pss_rsae_sha512:rsa_pkcs1_sha512:rsa_pkcs1_sha1";

trait AsyncIo: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T> AsyncIo for T where T: AsyncRead + AsyncWrite + Unpin + Send {}
type BoxedIo = Pin<Box<dyn AsyncIo>>;

fn connector() -> anyhow::Result<SslConnector> {
    let mut connector = SslConnector::builder(SslMethod::tls())?;
    connector.set_cipher_list(TLS12_CIPHERS)?;
    connector.set_curves_list(CURVES)?;
    connector.set_sigalgs_list(SIGALGS)?;
    if let Ok(path) = std::env::var("SSL_CERT_FILE") {
        connector.set_ca_file(path)?;
    }
    let ciphers = [0x1301_u16, 0x1302, 0x1303];
    let flags = [0_u32; 3];
    let result = unsafe {
        boring_sys::SSL_CTX_set1_tls13_ciphers(
            connector.as_ptr(),
            ciphers.as_ptr(),
            flags.as_ptr(),
            ciphers.len(),
        )
    };
    if result != 1 {
        return Err(boring::error::ErrorStack::get().into());
    }
    Ok(connector.build())
}

async fn tcp_connect(host: &str, port: u16) -> anyhow::Result<TcpStream> {
    let stream = TcpStream::connect((host, port))
        .await
        .with_context(|| format!("连接 {host}:{port} 失败"))?;
    stream.set_nodelay(true)?;
    Ok(stream)
}

async fn tls_connect(stream: BoxedIo, host: &str) -> anyhow::Result<BoxedIo> {
    let connector = connector()?;
    let stream = tokio_boring::connect(connector.configure()?, host, stream)
        .await
        .map_err(|error| anyhow!("TLS 握手失败: {error}"))?;
    Ok(Box::pin(stream))
}

fn proxy_credentials(url: &reqwest::Url, proxy: &ProxyConfig) -> anyhow::Result<Option<String>> {
    let username = if let Some(username) = proxy.username.clone() {
        Some(username)
    } else if url.username().is_empty() {
        None
    } else {
        Some(urlencoding::decode(url.username())?.into_owned())
    };
    let password = if let Some(password) = proxy.password.clone() {
        Some(password)
    } else if let Some(password) = url.password() {
        Some(urlencoding::decode(password)?.into_owned())
    } else {
        None
    };
    Ok(match (username, password) {
        (Some(username), Some(password)) => {
            Some(base64::engine::general_purpose::STANDARD.encode(format!("{username}:{password}")))
        }
        _ => None,
    })
}

async fn read_headers(stream: &mut BoxedIo) -> anyhow::Result<Vec<u8>> {
    let mut data = Vec::new();
    while !data.ends_with(b"\r\n\r\n") {
        if data.len() >= 16384 {
            bail!("代理响应头过大");
        }
        let mut byte = [0_u8; 1];
        let count = stream.read(&mut byte).await?;
        if count == 0 {
            bail!("代理提前断开连接");
        }
        data.push(byte[0]);
    }
    Ok(data)
}

async fn http_connect(
    mut stream: BoxedIo,
    target: &str,
    auth: Option<String>,
) -> anyhow::Result<BoxedIo> {
    let mut request = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n");
    if let Some(auth) = auth {
        request.push_str(&format!("Proxy-Authorization: Basic {auth}\r\n"));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).await?;
    stream.flush().await?;
    let response = read_headers(&mut stream).await?;
    let status = response
        .split(|byte| *byte == b' ')
        .nth(1)
        .and_then(|value| std::str::from_utf8(value).ok())
        .and_then(|value| value.parse::<u16>().ok());
    if status != Some(200) {
        bail!("代理 CONNECT 失败: {}", String::from_utf8_lossy(&response));
    }
    Ok(stream)
}

async fn socks5_connect(
    mut stream: BoxedIo,
    target: &str,
    auth: Option<String>,
) -> anyhow::Result<BoxedIo> {
    if auth.is_some() {
        stream.write_all(&[5, 2, 0, 2]).await?;
    } else {
        stream.write_all(&[5, 1, 0]).await?;
    }
    let mut response = [0_u8; 2];
    stream.read_exact(&mut response).await?;
    if response[0] != 5 || response[1] == 255 {
        bail!("SOCKS5 握手被拒绝");
    }
    if response[1] == 2 {
        let Some(auth) = auth else {
            bail!("SOCKS5 代理要求认证");
        };
        let decoded = base64::engine::general_purpose::STANDARD.decode(auth)?;
        let credentials = String::from_utf8(decoded)?;
        let Some((username, password)) = credentials.split_once(':') else {
            bail!("SOCKS5 代理认证格式无效");
        };
        if username.len() > 255 || password.len() > 255 {
            bail!("SOCKS5 代理认证过长");
        }
        let mut request = vec![1, username.len() as u8];
        request.extend_from_slice(username.as_bytes());
        request.push(password.len() as u8);
        request.extend_from_slice(password.as_bytes());
        stream.write_all(&request).await?;
        stream.read_exact(&mut response).await?;
        if response[1] != 0 {
            bail!("SOCKS5 代理认证失败");
        }
    } else if response[1] != 0 {
        bail!("SOCKS5 代理认证方式不支持");
    }
    let Some((host, port)) = target.rsplit_once(':') else {
        bail!("目标地址缺少端口");
    };
    if host.len() > 255 {
        bail!("目标主机名过长");
    }
    let port: u16 = port.parse()?;
    let mut request = vec![5, 1, 0, 3, host.len() as u8];
    request.extend_from_slice(host.as_bytes());
    request.extend_from_slice(&port.to_be_bytes());
    stream.write_all(&request).await?;
    let mut reply = [0_u8; 4];
    stream.read_exact(&mut reply).await?;
    if reply[1] != 0 {
        bail!("SOCKS5 CONNECT 失败: {}", reply[1]);
    }
    let address_len = match reply[3] {
        1 => 4,
        4 => 16,
        3 => {
            let mut len = [0_u8; 1];
            stream.read_exact(&mut len).await?;
            len[0] as usize
        }
        _ => bail!("SOCKS5 返回了无效地址"),
    };
    let mut remaining = vec![0_u8; address_len + 2];
    stream.read_exact(&mut remaining).await?;
    Ok(stream)
}

async fn transport_stream(
    target_host: &str,
    target_port: u16,
    proxy: Option<&ProxyConfig>,
) -> anyhow::Result<BoxedIo> {
    let Some(proxy) = proxy else {
        return Ok(Box::pin(tcp_connect(target_host, target_port).await?));
    };
    let url = reqwest::Url::parse(&proxy.url).context("解析代理 URL 失败")?;
    let proxy_host = url.host_str().ok_or_else(|| anyhow!("代理缺少主机名"))?;
    let proxy_port = url
        .port_or_known_default()
        .ok_or_else(|| anyhow!("代理缺少端口"))?;
    let auth = proxy_credentials(&url, proxy)?;
    let target = format!("{target_host}:{target_port}");
    match url.scheme() {
        "http" | "https" => {
            let stream: BoxedIo = Box::pin(tcp_connect(proxy_host, proxy_port).await?);
            let stream = if url.scheme() == "https" {
                tls_connect(stream, proxy_host).await?
            } else {
                stream
            };
            http_connect(stream, &target, auth).await
        }
        "socks5" | "socks5h" => {
            let stream: BoxedIo = Box::pin(tcp_connect(proxy_host, proxy_port).await?);
            socks5_connect(stream, &target, auth).await
        }
        scheme => bail!("不支持的代理协议: {scheme}"),
    }
}

fn timeout_error(message: &'static str) -> anyhow::Error {
    std::io::Error::new(std::io::ErrorKind::TimedOut, message).into()
}

pub async fn execute(
    request: reqwest::Request,
    proxy: Option<&ProxyConfig>,
    connect_timeout: Duration,
    read_timeout: Duration,
) -> anyhow::Result<reqwest::Response> {
    let deadline = request.timeout().map(|duration| Instant::now() + *duration);
    let future = execute_inner(request, proxy, connect_timeout, read_timeout, deadline);
    if let Some(deadline) = deadline {
        timeout_at(deadline, future)
            .await
            .map_err(|_| timeout_error("上游请求总超时"))?
    } else {
        future.await
    }
}

async fn execute_inner(
    request: reqwest::Request,
    proxy: Option<&ProxyConfig>,
    connect_timeout: Duration,
    read_timeout: Duration,
    deadline: Option<Instant>,
) -> anyhow::Result<reqwest::Response> {
    let host = request
        .url()
        .host_str()
        .ok_or_else(|| anyhow!("请求缺少主机名"))?
        .to_string();
    let port = request.url().port_or_known_default().unwrap_or(443);
    let is_https = request.url().scheme() == "https";
    let stream = timeout(connect_timeout, async {
        let stream = transport_stream(&host, port, proxy).await?;
        if is_https {
            tls_connect(stream, &host).await
        } else {
            Ok(stream)
        }
    })
    .await
    .map_err(|_| timeout_error("上游连接超时"))??;
    let method = request.method().clone();
    let uri = match request.url().query() {
        Some(query) => format!("{}?{query}", request.url().path()),
        None => request.url().path().to_string(),
    };
    let mut builder = http::Request::builder().method(method).uri(uri);
    for (name, value) in request.headers() {
        builder = builder.header(name, value);
    }
    if !request.headers().contains_key(http::header::HOST) {
        let default_port = (request.url().scheme() == "https" && port == 443)
            || (request.url().scheme() == "http" && port == 80);
        let host_header = if default_port {
            host
        } else {
            format!("{host}:{port}")
        };
        builder = builder.header(http::header::HOST, host_header);
    }
    let body = match request.body() {
        Some(body) => body
            .as_bytes()
            .ok_or_else(|| anyhow!("BoringSSL 传输仅支持内存请求体"))?,
        None => &[],
    };
    let request = builder.body(Full::new(Bytes::copy_from_slice(body)))?;
    let (mut sender, connection) = http1::handshake(TokioIo::new(stream)).await?;
    tokio::spawn(connection);
    let response = timeout(read_timeout, sender.send_request(request))
        .await
        .map_err(|_| timeout_error("读取上游响应头超时"))??;
    let (parts, body) = response.into_parts();
    let body = BodyStream::new(body);
    let stream = futures::stream::unfold(body, move |mut body| async move {
        loop {
            let next = timeout(read_timeout, body.next());
            let result = if let Some(deadline) = deadline {
                match timeout_at(deadline, next).await {
                    Ok(Ok(result)) => result,
                    Ok(Err(_)) => {
                        return Some((Err(timeout_error("读取上游响应体超时")), body));
                    }
                    Err(_) => return Some((Err(timeout_error("上游请求总超时")), body)),
                }
            } else {
                match next.await {
                    Ok(result) => result,
                    Err(_) => {
                        return Some((Err(timeout_error("读取上游响应体超时")), body));
                    }
                }
            };
            match result {
                Some(Ok(frame)) => {
                    if let Ok(data) = frame.into_data() {
                        return Some((Ok(data), body));
                    }
                }
                Some(Err(error)) => return Some((Err(anyhow!(error)), body)),
                None => return None,
            }
        }
    });
    let response = http::Response::from_parts(parts, reqwest::Body::wrap_stream(stream));
    Ok(response.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boring_connector_accepts_the_captured_node_configuration() {
        connector().unwrap();
    }
}
