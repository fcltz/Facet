use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::error::{AppError, ErrorCode};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Socks5Reply {
    Succeeded,
    GeneralFailure,
    NotAllowed,
    NetworkUnreachable,
    HostUnreachable,
    ConnectionRefused,
    TtlExpired,
    CommandNotSupported,
    AddressTypeNotSupported,
    Other(u8),
}

impl Socks5Reply {
    pub fn from_code(code: u8) -> Self {
        match code {
            0x00 => Self::Succeeded,
            0x01 => Self::GeneralFailure,
            0x02 => Self::NotAllowed,
            0x03 => Self::NetworkUnreachable,
            0x04 => Self::HostUnreachable,
            0x05 => Self::ConnectionRefused,
            0x06 => Self::TtlExpired,
            0x07 => Self::CommandNotSupported,
            0x08 => Self::AddressTypeNotSupported,
            other => Self::Other(other),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Succeeded => "Succeeded",
            Self::GeneralFailure => "GeneralFailure",
            Self::NotAllowed => "NotAllowed",
            Self::NetworkUnreachable => "NetworkUnreachable",
            Self::HostUnreachable => "HostUnreachable",
            Self::ConnectionRefused => "ConnectionRefused",
            Self::TtlExpired => "TTLExpired",
            Self::CommandNotSupported => "CommandNotSupported",
            Self::AddressTypeNotSupported => "AddressTypeNotSupported",
            Self::Other(_) => "UnknownReply",
        }
    }

    pub fn is_target_reply(self) -> bool {
        matches!(
            self,
            Self::NetworkUnreachable
                | Self::HostUnreachable
                | Self::ConnectionRefused
                | Self::TtlExpired
        )
    }
}

#[derive(Debug)]
pub enum Socks5Error {
    Io(std::io::Error),
    InvalidProtocol(String),
    NoAcceptableMethod,
    AuthenticationFailed,
    CredentialTooLong,
    HostTooLong,
    Rejected(Socks5Reply),
}

impl Socks5Error {
    pub fn is_auth_failed(&self) -> bool {
        matches!(self, Self::AuthenticationFailed | Self::NoAcceptableMethod)
    }

    pub fn is_target_error(&self) -> bool {
        matches!(self, Self::Rejected(reply) if reply.is_target_reply())
    }

    pub fn to_app_error(&self) -> AppError {
        if self.is_auth_failed() {
            return AppError::with_details(
                ErrorCode::ProxyAuthFailed,
                "O proxy SOCKS5 recusou o usuário ou a senha",
                serde_json::json!({ "proxyStatus": 597 }),
            );
        }
        match self {
            Self::Io(err) if err.kind() == std::io::ErrorKind::TimedOut => {
                AppError::with_details(
                    ErrorCode::ProxyTimeout,
                    "O proxy SOCKS5 não respondeu a tempo",
                    serde_json::json!({ "proxyStatus": 504 }),
                )
            }
            Self::Rejected(reply) if reply.is_target_reply() => {
                AppError::new(ErrorCode::ProxyUnreachable, self.to_string())
            }
            _ => AppError::with_details(
                ErrorCode::ProxyUnreachable,
                self.to_string(),
                serde_json::json!({ "proxyStatus": 599 }),
            ),
        }
    }
}

impl fmt::Display for Socks5Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "SOCKS5 I/O error: {err}"),
            Self::InvalidProtocol(msg) => write!(f, "SOCKS5 protocol error: {msg}"),
            Self::NoAcceptableMethod => write!(f, "Socks5 Authentication failed"),
            Self::AuthenticationFailed => write!(f, "Socks5 Authentication failed"),
            Self::CredentialTooLong => write!(f, "SOCKS5 username or password exceeds 255 bytes"),
            Self::HostTooLong => write!(f, "SOCKS5 target hostname exceeds 255 bytes"),
            Self::Rejected(reply) => {
                write!(f, "Socks5 proxy rejected connection - {}", reply.label())
            }
        }
    }
}

impl std::error::Error for Socks5Error {}

impl From<std::io::Error> for Socks5Error {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

/// Connects to an upstream SOCKS5 server and establishes a tunnel to `(target_host, target_port)`.
pub async fn connect_socks5(
    proxy_host: &str,
    proxy_port: u16,
    target_host: &str,
    target_port: u16,
    username: &str,
    password: Option<&str>,
) -> Result<TcpStream, Socks5Error> {
    let mut stream = TcpStream::connect((proxy_host, proxy_port)).await?;
    handshake_socks5(&mut stream, target_host, target_port, username, password).await?;
    Ok(stream)
}

/// Performs RFC 1928 method negotiation, optional RFC 1929 username/password auth,
/// and RFC 1928 CONNECT request on an already-connected stream to the SOCKS5 proxy.
pub async fn handshake_socks5<S>(
    stream: &mut S,
    target_host: &str,
    target_port: u16,
    username: &str,
    password: Option<&str>,
) -> Result<(), Socks5Error>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let has_creds = !username.is_empty() || password.is_some_and(|p| !p.is_empty());
    if has_creds {
        // Offer No Auth (0x00) and Username/Password (0x02)
        stream.write_all(&[0x05, 0x02, 0x00, 0x02]).await?;
    } else {
        stream.write_all(&[0x05, 0x01, 0x00]).await?;
    }

    let mut method_resp = [0u8; 2];
    stream.read_exact(&mut method_resp).await?;
    if method_resp[0] != 0x05 {
        return Err(Socks5Error::InvalidProtocol(format!(
            "unexpected SOCKS version {}",
            method_resp[0]
        )));
    }

    match method_resp[1] {
        0x00 => {}
        0x02 => {
            if !has_creds {
                return Err(Socks5Error::AuthenticationFailed);
            }
            let pass = password.unwrap_or("");
            let u_bytes = username.as_bytes();
            let p_bytes = pass.as_bytes();
            if u_bytes.len() > 255 || p_bytes.len() > 255 {
                return Err(Socks5Error::CredentialTooLong);
            }
            let mut auth_req = Vec::with_capacity(3 + u_bytes.len() + p_bytes.len());
            auth_req.push(0x01); // RFC 1929 subnegotiation version
            auth_req.push(u_bytes.len() as u8);
            auth_req.extend_from_slice(u_bytes);
            auth_req.push(p_bytes.len() as u8);
            auth_req.extend_from_slice(p_bytes);
            stream.write_all(&auth_req).await?;

            let mut auth_resp = [0u8; 2];
            stream.read_exact(&mut auth_resp).await?;
            if auth_resp[0] != 0x01 || auth_resp[1] != 0x00 {
                return Err(Socks5Error::AuthenticationFailed);
            }
        }
        0xFF => return Err(Socks5Error::NoAcceptableMethod),
        other => {
            return Err(Socks5Error::InvalidProtocol(format!(
                "unsupported auth method 0x{other:02x}"
            )));
        }
    }

    // Build CONNECT request (RFC 1928)
    let clean_host = target_host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(target_host);

    let mut req = Vec::with_capacity(10 + clean_host.len());
    req.extend_from_slice(&[0x05, 0x01, 0x00]); // VER=5, CMD=CONNECT, RSV=0

    if let Ok(v4) = clean_host.parse::<Ipv4Addr>() {
        req.push(0x01);
        req.extend_from_slice(&v4.octets());
    } else if let Ok(v6) = clean_host.parse::<Ipv6Addr>() {
        req.push(0x04);
        req.extend_from_slice(&v6.octets());
    } else {
        let host_bytes = clean_host.as_bytes();
        if host_bytes.is_empty() || host_bytes.len() > 255 {
            return Err(Socks5Error::HostTooLong);
        }
        req.push(0x03);
        req.push(host_bytes.len() as u8);
        req.extend_from_slice(host_bytes);
    }
    req.extend_from_slice(&target_port.to_be_bytes());
    stream.write_all(&req).await?;

    // Read CONNECT reply
    let mut head = [0u8; 4];
    stream.read_exact(&mut head).await?;
    if head[0] != 0x05 {
        return Err(Socks5Error::InvalidProtocol(format!(
            "unexpected SOCKS reply version {}",
            head[0]
        )));
    }
    let reply = Socks5Reply::from_code(head[1]);
    let atyp = head[3];
    match atyp {
        0x01 => {
            let mut addr = [0u8; 4];
            stream.read_exact(&mut addr).await?;
        }
        0x03 => {
            let mut len = [0u8; 1];
            stream.read_exact(&mut len).await?;
            let mut domain = vec![0u8; len[0] as usize];
            stream.read_exact(&mut domain).await?;
        }
        0x04 => {
            let mut addr = [0u8; 16];
            stream.read_exact(&mut addr).await?;
        }
        other => {
            return Err(Socks5Error::InvalidProtocol(format!(
                "invalid ATYP 0x{other:02x}"
            )));
        }
    }
    let mut port_buf = [0u8; 2];
    stream.read_exact(&mut port_buf).await?;

    if reply != Socks5Reply::Succeeded {
        return Err(Socks5Error::Rejected(reply));
    }

    Ok(())
}
