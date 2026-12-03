//! Listener configuration. Loopback is enforced here and re-checked at bind.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::Duration;

/// hyper refuses a smaller read buffer.
const MIN_HEADER_BYTES: usize = 8192;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    #[error("refusing non-loopback bind address {0}; only literal 127.0.0.1 or ::1 is allowed")]
    NonLoopback(IpAddr),
    #[error("invalid limit: {0}")]
    InvalidLimit(&'static str),
}

#[derive(Debug, Clone)]
pub struct ServerConfig {
    bind_ip: IpAddr,
    /// 0 = ephemeral (default).
    pub port: u16,
    /// Exit after this long without a request (default 30 minutes).
    pub idle_timeout: Duration,
    /// Concurrent connections; further ones are closed immediately.
    pub max_connections: usize,
    /// Read buffer cap: bounds request line plus all headers.
    pub max_header_bytes: usize,
    pub max_header_count: usize,
    /// Time allowed to receive a complete header block.
    pub header_read_timeout: Duration,
    /// Hard cap on one connection's lifetime (idle keep-alives included).
    pub connection_lifetime: Duration,
    /// Cap on one read-model call.
    pub request_timeout: Duration,
    /// Concurrent blocking read-model calls; more get `503 busy`.
    pub max_blocking_reads: usize,
}

impl ServerConfig {
    fn defaults(bind_ip: IpAddr) -> Self {
        Self {
            bind_ip,
            port: 0,
            idle_timeout: Duration::from_secs(30 * 60),
            max_connections: 32,
            max_header_bytes: 16 * 1024,
            max_header_count: 64,
            header_read_timeout: Duration::from_secs(5),
            connection_lifetime: Duration::from_secs(5 * 60),
            request_timeout: Duration::from_secs(15),
            max_blocking_reads: 4,
        }
    }

    /// Only the literal `127.0.0.1` or `::1` is accepted (no hostnames, no
    /// other 127/8 address, never unspecified).
    pub fn new(bind_ip: IpAddr) -> Result<Self, ConfigError> {
        let cfg = Self::defaults(bind_ip);
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn loopback_v4() -> Self {
        Self::defaults(IpAddr::V4(Ipv4Addr::LOCALHOST))
    }

    pub fn loopback_v6() -> Self {
        Self::defaults(IpAddr::V6(Ipv6Addr::LOCALHOST))
    }

    pub fn bind_ip(&self) -> IpAddr {
        self.bind_ip
    }

    /// Called by `new` and again at bind, because the public limit fields can
    /// be edited after construction.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.bind_ip != IpAddr::V4(Ipv4Addr::LOCALHOST)
            && self.bind_ip != IpAddr::V6(Ipv6Addr::LOCALHOST)
        {
            return Err(ConfigError::NonLoopback(self.bind_ip));
        }
        if self.max_connections == 0 {
            return Err(ConfigError::InvalidLimit("max_connections must be >= 1"));
        }
        if self.max_header_bytes < MIN_HEADER_BYTES {
            return Err(ConfigError::InvalidLimit(
                "max_header_bytes must be >= 8192",
            ));
        }
        if self.max_blocking_reads == 0 {
            return Err(ConfigError::InvalidLimit("max_blocking_reads must be >= 1"));
        }
        if self.max_header_count == 0 {
            return Err(ConfigError::InvalidLimit("max_header_count must be >= 1"));
        }
        if self.idle_timeout.is_zero()
            || self.header_read_timeout.is_zero()
            || self.connection_lifetime.is_zero()
            || self.request_timeout.is_zero()
        {
            return Err(ConfigError::InvalidLimit("timeouts must be non-zero"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_literal_loopbacks() {
        assert!(ServerConfig::new("127.0.0.1".parse().unwrap()).is_ok());
        assert!(ServerConfig::new("::1".parse().unwrap()).is_ok());
    }

    #[test]
    fn refuses_every_non_loopback_or_non_literal_address() {
        for s in [
            "0.0.0.0",
            "::",
            "192.168.1.10",
            "10.0.0.1",
            "8.8.8.8",
            "127.0.0.2",
            "::ffff:127.0.0.1",
            "fe80::1",
        ] {
            let ip: IpAddr = s.parse().unwrap();
            assert_eq!(
                ServerConfig::new(ip).unwrap_err(),
                ConfigError::NonLoopback(ip),
                "{s}"
            );
        }
    }

    #[test]
    fn defaults_are_ephemeral_port_and_30_minute_idle() {
        let c = ServerConfig::loopback_v4();
        assert_eq!(c.port, 0);
        assert_eq!(c.idle_timeout, Duration::from_secs(1800));
    }

    #[test]
    fn rejects_degenerate_limits() {
        let mut c = ServerConfig::loopback_v4();
        c.max_header_bytes = 100;
        assert!(c.validate().is_err());
        let mut c = ServerConfig::loopback_v4();
        c.max_connections = 0;
        assert!(c.validate().is_err());
        let mut c = ServerConfig::loopback_v4();
        c.idle_timeout = Duration::ZERO;
        assert!(c.validate().is_err());
    }
}
