use super::AuthError;
use super::super::{ParsingError, SerializeError};
use std::fmt;

use bytes::{Buf, BufMut, BytesMut};
use std::net::SocketAddr;

///  +----+----------+----------+
/// |VER | NMETHODS | METHODS  |
/// +----+----------+----------+
/// | 1  |    1     | 1 to 255 |
/// +----+----------+----------+
#[derive(Debug, PartialEq)]
pub struct NegotiationReq<'a>(pub &'a AuthMethod);

/// +----+--------+
/// |VER | METHOD |
/// +----+--------+
/// | 1  |   1    |
/// +----+--------+
#[derive(Debug, PartialEq)]
pub struct NegotiationRes(pub AuthMethod);

/// +----+------+----------+------+----------+
/// |VER | ULEN |  UNAME   | PLEN |  PASSWD  |
/// +----+------+----------+------+----------+
/// | 1  |  1   | 1 to 255 |  1   | 1 to 255 |
/// +----+------+----------+------+----------+
#[derive(PartialEq)]
pub struct AuthenticationReq<'a>(pub &'a str, pub &'a str);

impl fmt::Debug for AuthenticationReq<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthenticationReq").finish_non_exhaustive()
    }
}

/// +----+--------+
/// |VER | STATUS |
/// +----+--------+
/// | 1  |   1    |
/// +----+--------+
#[derive(Debug, PartialEq)]
pub struct AuthenticationRes(pub bool);

/// +----+-----+-------+------+----------+----------+
/// |VER | CMD |  RSV  | ATYP | DST.ADDR | DST.PORT |
/// +----+-----+-------+------+----------+----------+
/// | 1  |  1  | X'00' |  1   | Variable |    2     |
/// +----+-----+-------+------+----------+----------+
#[derive(Debug, PartialEq)]
pub struct ProxyReq<'a>(pub &'a Address);

/// +----+-----+-------+------+----------+----------+
/// |VER | REP |  RSV  | ATYP | BND.ADDR | BND.PORT |
/// +----+-----+-------+------+----------+----------+
/// | 1  |  1  | X'00' |  1   | Variable |    2     |
/// +----+-----+-------+------+----------+----------+
#[derive(Debug, PartialEq)]
pub struct ProxyRes(pub Status);

#[repr(u8)]
#[derive(Debug, Copy, Clone, PartialEq)]
pub enum AuthMethod {
    NoAuth = 0x00,
    UserPass = 0x02,
    NoneAcceptable = 0xFF,
}

#[derive(Debug, PartialEq)]
pub enum Address {
    Socket(SocketAddr),
    Domain(String, u16),
}

#[derive(Debug, Copy, Clone, PartialEq)]
pub enum Status {
    Success,
    GeneralServerFailure,
    ConnectionNotAllowed,
    NetworkUnreachable,
    HostUnreachable,
    ConnectionRefused,
    TtlExpired,
    CommandNotSupported,
    AddressTypeNotSupported,
}

impl NegotiationReq<'_> {
    pub fn write_to_buf(&self, buf: &mut BytesMut) {
        buf.put_u8(0x05); // Version
        buf.put_u8(0x01); // Number of authentication methods
        buf.put_u8(*self.0 as u8); // Authentication method
    }
}

impl TryFrom<&mut &[u8]> for NegotiationRes {
    type Error = ParsingError;

    fn try_from(buf: &mut &[u8]) -> Result<Self, ParsingError> {
        if buf.remaining() < 2 {
            return Err(ParsingError::Incomplete);
        }

        if buf.get_u8() != 0x05 {
            return Err(ParsingError::Other);
        }

        let method = buf.get_u8().try_into()?;
        Ok(Self(method))
    }
}

impl AuthenticationReq<'_> {
    pub fn len(&self) -> usize {
        3 + self.0.len() + self.1.len()
    }

    pub fn lengths(&self) -> Result<(u8, u8), AuthError> {
        let username = u8::try_from(self.0.len()).map_err(|_| AuthError::UsernameTooLong)?;
        let password = u8::try_from(self.1.len()).map_err(|_| AuthError::PasswordTooLong)?;
        Ok((username, password))
    }

    pub fn write_to_buf(&self, buf: &mut BytesMut) -> Result<(), AuthError> {
        let (username_len, password_len) = self.lengths()?;
        buf.put_u8(0x01); // Version
        buf.put_u8(username_len);
        buf.put_slice(self.0.as_bytes());
        buf.put_u8(password_len);
        buf.put_slice(self.1.as_bytes());
        Ok(())
    }
}

impl TryFrom<&mut &[u8]> for AuthenticationRes {
    type Error = ParsingError;

    fn try_from(buf: &mut &[u8]) -> Result<Self, ParsingError> {
        if buf.remaining() < 2 {
            return Err(ParsingError::Incomplete);
        }

        if buf.get_u8() != 0x01 {
            return Err(ParsingError::Other);
        }

        if buf.get_u8() == 0 {
            Ok(Self(true))
        } else {
            Ok(Self(false))
        }
    }
}

impl ProxyReq<'_> {
    pub fn len(&self) -> usize {
        match self.0 {
            Address::Socket(SocketAddr::V4(_)) => 10,
            Address::Socket(SocketAddr::V6(_)) => 22,
            Address::Domain(domain, _) => 7 + domain.len(),
        }
    }

    pub fn write_to_buf(&self, buf: &mut BytesMut) -> Result<(), SerializeError> {
        buf.put_slice(&[0x05, 0x01, 0x00]); // Version, CONNECT, reserved
        match self.0 {
            Address::Socket(SocketAddr::V4(v4)) => {
                buf.put_u8(0x01);
                buf.put_slice(&v4.ip().octets());
                buf.put_u16(v4.port());
            }
            Address::Socket(SocketAddr::V6(v6)) => {
                buf.put_u8(0x04);
                buf.put_slice(&v6.ip().octets());
                buf.put_u16(v6.port());
            }
            Address::Domain(domain, port) => {
                let len = u8::try_from(domain.len()).map_err(|_| SerializeError::WouldOverflow)?;
                buf.put_u8(0x03);
                buf.put_u8(len);
                buf.put_slice(domain.as_bytes());
                buf.put_u16(*port);
            }
        }
        Ok(())
    }
}

impl TryFrom<&mut &[u8]> for ProxyRes {
    type Error = ParsingError;

    fn try_from(buf: &mut &[u8]) -> Result<Self, ParsingError> {
        if buf.remaining() < 4 {
            return Err(ParsingError::Incomplete);
        }

        // VER
        if buf.get_u8() != 0x05 {
            return Err(ParsingError::Other);
        }

        // REP
        let status = buf.get_u8().try_into()?;

        // RSV
        if buf.get_u8() != 0x00 {
            return Err(ParsingError::Other);
        }

        // CONNECT ignores the bound address, but still validates and consumes it.
        let addr_len = match buf.get_u8() {
            0x01 => 4,
            0x04 => 16,
            0x03 => {
                if buf.is_empty() {
                    return Err(ParsingError::Incomplete);
                }
                let len = usize::from(buf.get_u8());
                if len == 0 {
                    return Err(ParsingError::Other);
                }
                if buf.remaining() < len + 2 {
                    return Err(ParsingError::Incomplete);
                }
                std::str::from_utf8(&buf[..len]).map_err(|_| ParsingError::Other)?;
                len
            }
            _ => return Err(ParsingError::Other),
        };
        if buf.remaining() < addr_len + 2 {
            return Err(ParsingError::Incomplete);
        }
        buf.advance(addr_len + 2);

        Ok(Self(status))
    }
}

impl ProxyRes {
    pub(super) fn frame_len(buf: &[u8]) -> usize {
        match buf.get(3) {
            Some(0x01) => 10,
            Some(0x04) => 22,
            Some(0x03) => buf.get(4).map_or(5, |&len| 7 + usize::from(len)),
            // Four bytes suffice for the parser to reject an invalid address type.
            _ => 4,
        }
    }
}

impl TryFrom<u8> for Status {
    type Error = ParsingError;

    fn try_from(byte: u8) -> Result<Self, Self::Error> {
        Ok(match byte {
            0x00 => Self::Success,

            0x01 => Self::GeneralServerFailure,
            0x02 => Self::ConnectionNotAllowed,
            0x03 => Self::NetworkUnreachable,
            0x04 => Self::HostUnreachable,
            0x05 => Self::ConnectionRefused,
            0x06 => Self::TtlExpired,
            0x07 => Self::CommandNotSupported,
            0x08 => Self::AddressTypeNotSupported,
            _ => return Err(ParsingError::Other),
        })
    }
}

impl TryFrom<u8> for AuthMethod {
    type Error = ParsingError;

    fn try_from(byte: u8) -> Result<Self, Self::Error> {
        Ok(match byte {
            0x00 => Self::NoAuth,
            0x02 => Self::UserPass,
            0xFF => Self::NoneAcceptable,

            _ => return Err(ParsingError::Other),
        })
    }
}

impl std::fmt::Display for Status {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Success => "success",
            Self::GeneralServerFailure => "general server failure",
            Self::ConnectionNotAllowed => "connection not allowed",
            Self::NetworkUnreachable => "network unreachable",
            Self::HostUnreachable => "host unreachable",
            Self::ConnectionRefused => "connection refused",
            Self::TtlExpired => "ttl expired",
            Self::CommandNotSupported => "command not supported",
            Self::AddressTypeNotSupported => "address type not supported",
        })
    }
}


