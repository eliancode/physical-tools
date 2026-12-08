//! UDP discovery: `{"id":0,"method":7000}` to port 52700. The reply carries the serial number the MQTT topics need.
//!
//! A host firewall may drop the replies to a *broadcast* (they come from an address other than the one asked), so
//! the driver probes the configured host by unicast. [`discover_broadcast`] is for finding printers on the LAN.

use serde_json::{Value, json};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::time::Instant;

pub const DISCOVERY_PORT: u16 = 52700;

/// What a printer says about itself in answer to discovery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredPrinter {
    pub ip: String,
    pub serial: Option<String>,
    pub name: Option<String>,
    pub machine: Option<String>,
    pub protocol: Option<String>,
    /// An access code is set (`token_status == 1`).
    pub needs_access_code: bool,
    /// LAN-only mode is on (`lan_status == 1`). Without it the printer does not answer local clients.
    pub lan_only: bool,
}

pub(crate) fn parse_reply(raw: &[u8], from: IpAddr) -> Option<DiscoveredPrinter> {
    let v: Value = serde_json::from_slice(raw).ok()?;
    let r = v.get("result")?;
    let s = |k: &str| r.get(k).and_then(Value::as_str).map(str::to_string);
    Some(DiscoveredPrinter {
        ip: s("ip").unwrap_or_else(|| from.to_string()),
        serial: s("sn"),
        name: s("host_name"),
        machine: s("machine_model"),
        protocol: s("protocol_version").or_else(|| {
            r.get("protocol_version")
                .filter(|v| !v.is_null())
                .map(|v| v.to_string())
        }),
        needs_access_code: r.get("token_status").and_then(Value::as_i64) == Some(1),
        lan_only: r.get("lan_status").and_then(Value::as_i64) == Some(1),
    })
}

/// Ask `target` (a printer's address, or a broadcast address) for printers and collect the answers. With `first`,
/// return at the first answer instead of waiting out `wait`.
pub async fn discover(
    target: SocketAddr,
    wait: Duration,
    first: bool,
) -> std::io::Result<Vec<DiscoveredPrinter>> {
    let bind: SocketAddr = if target.is_ipv4() {
        (Ipv4Addr::UNSPECIFIED, 0).into()
    } else {
        (std::net::Ipv6Addr::UNSPECIFIED, 0).into()
    };
    let socket = UdpSocket::bind(bind).await?;
    socket.set_broadcast(true)?;
    socket
        .send_to(
            json!({"id": 0, "method": 7000}).to_string().as_bytes(),
            target,
        )
        .await?;
    let deadline = Instant::now() + wait;
    let mut found = Vec::new();
    let mut buf = vec![0u8; 8192];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        match tokio::time::timeout(left, socket.recv_from(&mut buf)).await {
            Err(_) => break,
            Ok(Err(e)) => return Err(e),
            Ok(Ok((n, from))) => {
                if let Some(p) = parse_reply(&buf[..n], from.ip()) {
                    found.push(p);
                    if first {
                        break;
                    }
                }
            }
        }
    }
    Ok(found)
}

/// Broadcast discovery on the local network.
pub async fn discover_broadcast(wait: Duration) -> std::io::Result<Vec<DiscoveredPrinter>> {
    discover((Ipv4Addr::BROADCAST, DISCOVERY_PORT).into(), wait, false).await
}

/// Unicast probe of one host; returns its serial or why there is none.
pub(crate) async fn probe_serial(host: &str, port: u16, wait: Duration) -> Result<String, String> {
    let addr = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| format!("cannot resolve {host}: {e}"))?
        .next()
        .ok_or_else(|| format!("cannot resolve {host}"))?;
    let found = discover(addr, wait, true)
        .await
        .map_err(|e| format!("discovery on UDP {port} failed: {e}"))?;
    let serial = found
        .into_iter()
        .find_map(|p| p.serial)
        .ok_or_else(|| {
            format!(
                "the printer at {host} did not answer discovery on UDP {port}: is it on, on the same network \
                 (not the guest Wi-Fi) and in LAN-only mode? Or set `serial` in the config"
            )
        })?;
    if crate::config::valid_serial(&serial) {
        Ok(serial)
    } else {
        Err(format!(
            "the printer at {host} reported an unusable serial number"
        ))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A one-shot fake CC2 discovery responder on localhost; returns its port.
    pub(crate) async fn fake_responder(reply: Value) -> u16 {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let port = socket.local_addr().unwrap().port();
        tokio::spawn(async move {
            let mut buf = [0u8; 512];
            while let Ok((n, from)) = socket.recv_from(&mut buf).await {
                let ok = serde_json::from_slice::<Value>(&buf[..n])
                    .map(|v| v["method"] == 7000 && v["id"] == 0)
                    .unwrap_or(false);
                if ok {
                    let _ = socket.send_to(reply.to_string().as_bytes(), from).await;
                }
            }
        });
        port
    }

    fn reply() -> Value {
        json!({"id": 0, "result": {"sn": "F012AB", "ip": "192.168.1.50", "host_name": "CC2-1",
               "machine_model": "Centauri Carbon 2", "protocol_version": "1.0.0",
               "token_status": 1, "lan_status": 1}})
    }

    #[tokio::test]
    async fn finds_a_printer_by_unicast() {
        let port = fake_responder(reply()).await;
        let found = discover(
            (Ipv4Addr::LOCALHOST, port).into(),
            Duration::from_secs(2),
            true,
        )
        .await
        .unwrap();
        assert_eq!(found.len(), 1);
        let p = &found[0];
        assert_eq!(p.serial.as_deref(), Some("F012AB"));
        assert_eq!(p.name.as_deref(), Some("CC2-1"));
        assert!(p.needs_access_code && p.lan_only);
        assert_eq!(
            probe_serial("127.0.0.1", port, Duration::from_secs(2))
                .await
                .unwrap(),
            "F012AB"
        );
    }

    #[tokio::test]
    async fn silence_is_an_explained_error() {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let port = socket.local_addr().unwrap().port();
        let err = probe_serial("127.0.0.1", port, Duration::from_millis(150))
            .await
            .unwrap_err();
        assert!(err.contains("did not answer discovery"), "{err}");
    }

    #[tokio::test]
    async fn an_unusable_serial_is_refused() {
        let port = fake_responder(json!({"result": {"sn": "a/b"}})).await;
        assert!(
            probe_serial("127.0.0.1", port, Duration::from_secs(2))
                .await
                .is_err()
        );
    }

    #[test]
    fn junk_replies_are_ignored() {
        assert!(parse_reply(b"not json", Ipv4Addr::LOCALHOST.into()).is_none());
        assert!(parse_reply(b"{}", Ipv4Addr::LOCALHOST.into()).is_none());
    }
}
