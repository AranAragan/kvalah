//! Native discovery v1 wire format. Advertisements are observations and grant no access.
use serde::{Deserialize, Serialize};
use socket2::{Domain, Protocol, Socket, Type};
use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet},
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};
use tokio::{net::UdpSocket, sync::mpsc, task::JoinHandle};
use tokio_util::sync::CancellationToken;

pub const DISCOVERY_PORT: u16 = 47318;
pub const PEER_PORT: u16 = 47317;
const LIMIT: usize = 2048;
const MAX_OBSERVED_PEERS: usize = 512;
const TTL: Duration = Duration::from_secs(35);

pub fn private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, _, _] = ip.octets();
            ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || (a == 100 && (64..=127).contains(&b))
        }
        IpAddr::V6(ip) => ip.to_ipv4_mapped().map_or_else(
            || ip.is_loopback() || ip.is_unicast_link_local() || ip.is_unique_local(),
            |v4| private_ip(v4.into()),
        ),
    }
}

pub fn valid_id(id: &str) -> bool {
    (8..=64).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

pub(crate) fn clean(text: &str, max: usize) -> String {
    let clean = text.replace(
        |c: char| c <= '\u{1f}' || matches!(c, '<' | '>' | '\u{7f}'),
        "",
    );
    let mut units = 0;
    clean
        .trim()
        .chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= max
        })
        .collect()
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LinkType {
    Thunderbolt,
    Ethernet,
    Wifi,
    Vpn,
    #[default]
    #[serde(other)]
    Other,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Link {
    #[serde(rename = "a", alias = "address")]
    pub address: Ipv4Addr,
    #[serde(rename = "t", alias = "type", default)]
    pub kind: LinkType,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Modes {
    #[serde(default)]
    pub tasks: bool,
    #[serde(default)]
    pub rpc: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Announcement {
    pub id: String,
    #[serde(default)]
    pub name: String,
    pub port: u16,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub platform: String,
    #[serde(default)]
    pub modes: Modes,
    #[serde(default, deserialize_with = "links")]
    pub links: Vec<Link>,
}

fn links<'de, D: serde::Deserializer<'de>>(value: D) -> Result<Vec<Link>, D::Error> {
    let value = serde_json::Value::deserialize(value)?;
    let values = value.as_array().map_or(&[][..], Vec::as_slice);
    Ok(values
        .iter()
        .take(8)
        .filter_map(|v| serde_json::from_value(v.clone()).ok())
        .collect())
}

impl Announcement {
    fn normalize(&mut self) -> io::Result<()> {
        if !valid_id(&self.id) || self.port == 0 {
            return Err(io::Error::other("invalid discovery advertisement"));
        }
        self.name = clean(&self.name, 64);
        self.version = clean(&self.version, 32);
        self.platform = clean(&self.platform, 16);
        self.links.truncate(8);
        self.links
            .retain(|l| !l.address.is_loopback() && private_ip(l.address.into()));
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
struct Datagram {
    kvalah: u8,
    #[serde(flatten)]
    message: Message,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Message {
    Probe { id: String },
    Announce(Announcement),
}

fn encode(message: Message) -> io::Result<Vec<u8>> {
    let encoded = serde_json::to_vec(&Datagram { kvalah: 1, message })?;
    if encoded.len() > LIMIT {
        return Err(io::Error::other(
            "discovery advertisement exceeds wire limit",
        ));
    }
    Ok(encoded)
}

fn decode(bytes: &[u8], remote: SocketAddr, own_id: &str) -> Option<Message> {
    if bytes.len() > LIMIT || !private_ip(remote.ip()) {
        return None;
    }
    let Datagram {
        kvalah: 1,
        mut message,
    } = serde_json::from_slice(bytes).ok()?
    else {
        return None;
    };
    let id = match &mut message {
        Message::Probe { id } => id.as_str(),
        Message::Announce(announcement) => {
            announcement.normalize().ok()?;
            if announcement.name.is_empty() {
                announcement.name = remote.ip().to_string();
            }
            &announcement.id
        }
    };
    (valid_id(id) && id != own_id).then_some(message)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ObservedPeer {
    pub announcement: Announcement,
    pub address: SocketAddr,
    pub link: LinkType,
}

struct Heard {
    record: ObservedPeer,
    at: Instant,
    addresses: Vec<(SocketAddr, LinkType, Instant)>,
}

type Seen = Arc<RwLock<HashMap<String, Heard>>>;

fn remember(seen: &Seen, announcement: Announcement, source: SocketAddr, at: Instant) -> bool {
    let mut seen = seen.write().unwrap_or_else(|e| e.into_inner());
    seen.retain(|_, item| at.saturating_duration_since(item.at) < TTL);
    if seen.len() >= MAX_OBSERVED_PEERS && !seen.contains_key(&announcement.id) {
        return false;
    }
    let link = announcement
        .links
        .iter()
        .find(|l| source.ip() == IpAddr::V4(l.address))
        .map_or(LinkType::Other, |l| l.kind);
    let mut addresses = seen
        .remove(&announcement.id)
        .map_or_else(Vec::new, |item| item.addresses);
    let endpoint = SocketAddr::new(source.ip(), announcement.port);
    let changed = !addresses.iter().any(|(address, kind, heard)| {
        *address == endpoint && *kind == link && at.saturating_duration_since(*heard) < TTL
    });
    addresses.retain(|(endpoint, _, seen)| {
        endpoint.ip() != source.ip() && at.saturating_duration_since(*seen) < TTL
    });
    if addresses.len() >= 16 {
        addresses.remove(0);
    }
    addresses.push((endpoint, link, at));
    let best = addresses
        .iter()
        .min_by_key(|(_, link, _)| *link)
        .expect("source inserted");
    let record = ObservedPeer {
        address: best.0,
        link: best.1,
        announcement,
    };
    seen.insert(
        record.announcement.id.clone(),
        Heard {
            record,
            at,
            addresses,
        },
    );
    changed
}

pub struct Discovery {
    id: String,
    socket: Arc<UdpSocket>,
    visible: Arc<RwLock<Option<Vec<u8>>>>,
    seen: Seen,
    stop: CancellationToken,
    task: Option<JoinHandle<()>>,
}

impl Discovery {
    pub fn bind(id: String, address: SocketAddr, cancel: CancellationToken) -> io::Result<Self> {
        Self::bind_reporting(id, address, cancel, None)
    }

    /// Notify the owner of newly observed addresses. The queue does not confer authority.
    pub fn bind_reporting(
        id: String,
        address: SocketAddr,
        cancel: CancellationToken,
        endpoint_events: Option<mpsc::Sender<String>>,
    ) -> io::Result<Self> {
        if !valid_id(&id)
            || !address.is_ipv4()
            || !(address.ip().is_unspecified() || private_ip(address.ip()))
        {
            return Err(io::Error::other("invalid discovery interface"));
        }
        let transport = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
        transport.set_reuse_address(true)?;
        // Darwin also requires SO_REUSEPORT when multiple Desktop processes
        // bind the shared broadcast port. Discovery remains unauthenticated.
        #[cfg(target_os = "macos")]
        transport.set_reuse_port(true)?;
        transport.set_broadcast(true)?;
        transport.set_nonblocking(true)?;
        transport.bind(&address.into())?;
        let socket = Arc::new(UdpSocket::from_std(transport.into())?);
        let seen: Seen = Arc::new(RwLock::new(HashMap::new()));
        let visible: Arc<RwLock<Option<Vec<u8>>>> = Arc::new(RwLock::new(None));
        let stop = cancel.child_token();
        let (rx, cache, advertised, cancel, own_id) = (
            socket.clone(),
            seen.clone(),
            visible.clone(),
            stop.clone(),
            id.clone(),
        );
        let task = tokio::spawn(async move {
            let mut buffer = [0; LIMIT + 1];
            loop {
                let (n, source) = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    received = rx.recv_from(&mut buffer) => match received {
                        Ok(result) => result,
                        Err(error) if error.kind() == io::ErrorKind::ConnectionReset
                            || (cfg!(windows) && error.raw_os_error() == Some(10040)) => continue,
                        Err(_) => break,
                    }
                };
                match decode(&buffer[..n], source, &own_id) {
                    Some(Message::Probe { .. }) => {
                        let wire = advertised.read().unwrap_or_else(|e| e.into_inner()).clone();
                        if let Some(wire) = wire {
                            let _ = rx.send_to(&wire, source).await;
                        }
                    }
                    Some(Message::Announce(packet)) => {
                        let id = packet.id.clone();
                        if remember(&cache, packet, source, Instant::now())
                            && let Some(events) = endpoint_events.as_ref()
                        {
                            let _ = events.try_send(id);
                        }
                    }
                    None => {}
                }
            }
        });
        Ok(Self {
            id,
            socket,
            visible,
            seen,
            stop,
            task: Some(task),
        })
    }

    pub fn address(&self) -> io::Result<SocketAddr> {
        self.socket.local_addr()
    }

    pub fn set_advertisement(&self, announcement: Option<Announcement>) -> io::Result<()> {
        let wire = match announcement {
            Some(mut announcement) if announcement.id == self.id => {
                announcement.normalize()?;
                Some(encode(Message::Announce(announcement))?)
            }
            Some(_) => return Err(io::Error::other("discovery identity differs from owner")),
            None => None,
        };
        *self.visible.write().unwrap_or_else(|e| e.into_inner()) = wire;
        Ok(())
    }

    pub async fn probe(&self, targets: &[SocketAddr]) -> io::Result<()> {
        let probe = encode(Message::Probe {
            id: self.id.clone(),
        })?;
        self.send(&probe, targets).await
    }

    pub async fn announce(&self, targets: &[SocketAddr]) -> io::Result<()> {
        let wire = self
            .visible
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(wire) = wire {
            self.send(&wire, targets).await?;
        }
        Ok(())
    }

    async fn send(&self, wire: &[u8], targets: &[SocketAddr]) -> io::Result<()> {
        if targets.len() > 64
            || targets.iter().any(|target| {
                target.port() == 0 || !matches!(target.ip(),IpAddr::V4(ip) if ip.is_broadcast() || private_ip(ip.into()))
            })
        {
            return Err(io::Error::other("invalid discovery targets"));
        }
        send_to_interfaces(targets, |target| self.socket.send_to(wire, target)).await
    }

    pub fn known(&self) -> Vec<ObservedPeer> {
        let now = Instant::now();
        let seen = self.seen.read().unwrap_or_else(|e| e.into_inner());
        let mut outputs: Vec<_> = seen
            .values()
            .filter(|item| now.saturating_duration_since(item.at) < TTL)
            .map(|item| {
                let mut record = item.record.clone();
                if let Some((address, kind, _)) = item
                    .addresses
                    .iter()
                    .filter(|(_, _, heard)| now.saturating_duration_since(*heard) < TTL)
                    .min_by_key(|(_, kind, _)| *kind)
                {
                    record.address = *address;
                    record.announcement.port = address.port();
                    record.link = *kind;
                }
                record
            })
            .collect();
        outputs.sort_by(|a, b| a.announcement.id.cmp(&b.announcement.id));
        outputs
    }

    /// Return only fresh, actually observed UDP source addresses and their original ports.
    pub fn endpoint_candidates(&self, id: &str) -> Vec<(SocketAddr, LinkType)> {
        let now = Instant::now();
        let seen = self.seen.read().unwrap_or_else(|e| e.into_inner());
        let mut candidates: Vec<_> = seen
            .get(id)
            .into_iter()
            .flat_map(|item| &item.addresses)
            .filter(|(_, _, heard)| now.saturating_duration_since(*heard) < TTL)
            .copied()
            .collect();
        candidates.sort_by_key(|(_, link, heard)| (*link, Reverse(*heard)));
        candidates
            .into_iter()
            .map(|(address, link, _)| (address, link))
            .collect()
    }

    pub async fn close(mut self) -> io::Result<()> {
        self.stop.cancel();
        if let Some(task) = self.task.take() {
            task.await.map_err(io::Error::other)?;
        }
        Ok(())
    }
}

impl Drop for Discovery {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

async fn send_to_interfaces<F>(
    targets: &[SocketAddr],
    mut send: impl FnMut(SocketAddr) -> F,
) -> io::Result<()>
where
    F: Future<Output = io::Result<usize>>,
{
    let mut first_error = None;
    let mut sent = false;
    for &target in targets {
        match send(target).await {
            Ok(_) => sent = true,
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
    }
    // A virtual adapter without a broadcast route must not prevent discovery
    // on the remaining physical interfaces. Preserve the error if none worked.
    if sent {
        return Ok(());
    }
    first_error.map_or(Ok(()), Err)
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Interface {
    pub name: String,
    pub address: Ipv4Addr,
    pub netmask: Ipv4Addr,
    pub kind: LinkType,
}

impl Interface {
    pub fn broadcast(&self) -> Ipv4Addr {
        (u32::from(self.address) | !u32::from(self.netmask)).into()
    }
}

/// Returns the interfaces selected by the OS. Inspectors use fixed local
/// executables and a bounded output budget.
pub async fn active_interfaces() -> io::Result<Vec<Interface>> {
    let mut distinct = HashSet::new();
    let mut interfaces = inspect_platform().await?;
    interfaces.retain(|item| {
        private_ip(item.address.into())
            && !item.address.is_loopback()
            && distinct.insert(item.address)
    });
    interfaces.sort_by_key(|item| {
        if item.address.is_link_local() && item.kind != LinkType::Thunderbolt {
            2
        } else if item.address.octets()[0] == 100 {
            1
        } else {
            0
        }
    });
    interfaces.truncate(64);
    Ok(interfaces)
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
fn netmask(prefix: u8) -> Option<Ipv4Addr> {
    if prefix > 32 {
        return None;
    }
    Some(
        u32::MAX
            .checked_shl(u32::from(32 - prefix))
            .unwrap_or(0)
            .into(),
    )
}

fn type_from_name(name: &str) -> LinkType {
    let lower = name.to_ascii_lowercase();
    if ["thunderbolt", "usb4"]
        .iter()
        .any(|word| lower.contains(word))
        || ["bridge", "tb"].iter().any(|prefix| {
            lower
                .strip_prefix(prefix)
                .is_some_and(|s| s.starts_with(|c: char| c.is_ascii_digit()))
        })
    {
        LinkType::Thunderbolt
    } else if ["wi-fi", "wifi", "wlan", "wireless", "airport", "802.11"]
        .iter()
        .any(|word| lower.contains(word))
        || lower.starts_with("wl")
    {
        LinkType::Wifi
    } else if ["tailscale", "zerotier", "wireguard", "vpn"]
        .iter()
        .any(|word| lower.contains(word))
        || ["utun", "wg", "tun", "tap", "zt"]
            .iter()
            .any(|prefix| lower.starts_with(prefix))
    {
        LinkType::Vpn
    } else if ["en", "eth", "em", "lan", "local area", "gigabit", "802.3"]
        .iter()
        .any(|prefix| lower.starts_with(prefix))
    {
        LinkType::Ethernet
    } else {
        LinkType::Other
    }
}

async fn inspect_command(executable: &std::path::Path, args: &[&str]) -> io::Result<String> {
    use std::process::Stdio;
    use tokio::io::AsyncReadExt;
    let mut command = tokio::process::Command::new(executable);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x08000000);
    let mut child = command.spawn()?;
    let mut out = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("interface output unavailable"))?
        .take(1_048_577);
    let (bytes, status) = tokio::time::timeout(Duration::from_secs(8), async {
        let mut bytes = Vec::new();
        out.read_to_end(&mut bytes).await?;
        drop(out);
        let status = child.wait().await?;
        Ok::<_, io::Error>((bytes, status))
    })
    .await??;
    if !status.success() || bytes.len() > 1_048_576 {
        return Err(io::Error::other("interface inspector failed"));
    }
    String::from_utf8(bytes).map_err(io::Error::other)
}

#[cfg(windows)]
async fn inspect_platform() -> io::Result<Vec<Interface>> {
    use std::path::PathBuf;
    let root =
        std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from("C:\\Windows"), PathBuf::from);
    let exe = root.join("System32/WindowsPowerShell/v1.0/powershell.exe");
    let script = "[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false); $adapters=@{}; Get-NetAdapter | ForEach-Object {$adapters[$_.ifIndex] = ($_.InterfaceDescription + ' ' + $_.MediaType)}; @(Get-NetIPAddress -AddressFamily IPv4 | Select-Object InterfaceAlias, IPAddress, PrefixLength, @{Name='Media'; Expression={$adapters[$_.InterfaceIndex]}}) | ConvertTo-Json -Compress";
    let output =
        inspect_command(&exe, &["-NoProfile", "-NonInteractive", "-Command", script]).await?;
    let value: serde_json::Value = serde_json::from_str(&output)?;
    let rows = if let serde_json::Value::Array(rows) = value {
        rows
    } else {
        vec![value]
    };
    Ok(rows
        .iter()
        .filter_map(|row| {
            let name = row["InterfaceAlias"].as_str()?.to_owned();
            let ty = type_from_name(row["Media"].as_str().unwrap_or_default());
            Some(Interface {
                kind: if ty == LinkType::Other {
                    type_from_name(&name)
                } else {
                    ty
                },
                name,
                address: row["IPAddress"].as_str()?.parse().ok()?,
                netmask: netmask(row["PrefixLength"].as_u64()?.try_into().ok()?)?,
            })
        })
        .collect())
}

#[cfg(target_os = "linux")]
async fn inspect_platform() -> io::Result<Vec<Interface>> {
    use std::path::Path;
    let exe = ["/usr/sbin/ip", "/usr/bin/ip", "/sbin/ip"]
        .into_iter()
        .map(Path::new)
        .find(|p| p.is_file())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "ip interface inspector unavailable",
            )
        })?;
    let output = inspect_command(exe, &["-json", "-4", "address", "show"]).await?;
    let rows: Vec<serde_json::Value> = serde_json::from_str(&output)?;
    let mut interfaces = Vec::new();
    for row in rows {
        let Some(name) = row["ifname"].as_str() else {
            continue;
        };
        if name.is_empty() || name.contains(['/', '\\']) || matches!(name, "." | "..") {
            continue;
        }
        let path = Path::new("/sys/class/net").join(name);
        let kind = if path.join("wireless").is_dir() {
            LinkType::Wifi
        } else {
            match std::fs::read_link(path.join("device/driver")) {
                Ok(driver)
                    if driver
                        .file_name()
                        .is_some_and(|name| name.to_string_lossy().contains("thunderbolt")) =>
                {
                    LinkType::Thunderbolt
                }
                Ok(_) => LinkType::Ethernet,
                Err(_) => type_from_name(name),
            }
        };
        let Some(ips) = row["addr_info"].as_array() else {
            continue;
        };
        interfaces.extend(ips.iter().filter_map(|ip| {
            Some(Interface {
                name: name.into(),
                kind,
                address: ip["local"].as_str()?.parse().ok()?,
                netmask: netmask(ip["prefixlen"].as_u64()?.try_into().ok()?)?,
            })
        }));
    }
    Ok(interfaces)
}

#[cfg(target_os = "macos")]
async fn inspect_platform() -> io::Result<Vec<Interface>> {
    use std::path::Path;
    let (devices, ports) = tokio::join!(
        inspect_command(Path::new("/sbin/ifconfig"), &["-a"]),
        inspect_command(
            Path::new("/usr/sbin/networksetup"),
            &["-listallhardwareports"]
        ),
    );
    let mut types = HashMap::new();
    let ports = ports.unwrap_or_default();
    let mut hardware = "";
    for line in ports.lines() {
        if let Some(value) = line.trim().strip_prefix("Hardware Port:") {
            hardware = value.trim();
        } else if let Some(name) = line.trim().strip_prefix("Device:") {
            types.insert(name.trim(), type_from_name(hardware));
            hardware = "";
        }
    }
    let devices = devices?;
    let mut name = "";
    let mut interfaces = Vec::new();
    for line in devices.lines() {
        if !line.starts_with(char::is_whitespace) {
            name = line.split_once(':').map_or("", |(name, _)| name);
        } else if let Some(tuple) = line.trim().strip_prefix("inet ") {
            let fields: Vec<_> = tuple.split_ascii_whitespace().collect();
            if let [address, "netmask", mask, ..] = fields.as_slice()
                && let (Ok(address), Some(mask)) = (
                    address.parse::<Ipv4Addr>(),
                    mask.strip_prefix("0x")
                        .and_then(|mask| u32::from_str_radix(mask, 16).ok()),
                )
            {
                interfaces.push(Interface {
                    name: name.into(),
                    address,
                    netmask: mask.into(),
                    kind: types
                        .get(name)
                        .copied()
                        .unwrap_or_else(|| type_from_name(name)),
                });
            }
        }
    }
    Ok(interfaces)
}

pub fn broadcast_targets(interfaces: &[Interface], port: u16) -> Vec<SocketAddr> {
    let mut seen = HashSet::new();
    let mut targets: Vec<_> = interfaces
        .iter()
        .map(Interface::broadcast)
        .filter(|address| seen.insert(*address))
        .map(|address| SocketAddr::from((address, port)))
        .collect();
    if targets.is_empty() {
        targets.push(SocketAddr::from((Ipv4Addr::BROADCAST, port)));
    }
    targets
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reannouncing_an_endpoint_only_updates_its_liveness() {
        let cache: Seen = Arc::new(RwLock::new(HashMap::new()));
        let source = "192.168.1.4:47318".parse().unwrap();
        let start = Instant::now();
        let mut announcement = Announcement {
            id: "worker-fixture".into(),
            name: "Fixture".into(),
            version: "1".into(),
            platform: "fixture".into(),
            port: 47317,
            modes: Modes {
                tasks: false,
                rpc: true,
            },
            links: Vec::new(),
        };
        assert!(remember(&cache, announcement.clone(), source, start));
        assert!(!remember(
            &cache,
            announcement.clone(),
            source,
            start + Duration::from_secs(10)
        ));
        announcement.port = 49123;
        assert!(remember(
            &cache,
            announcement.clone(),
            source,
            start + Duration::from_secs(11)
        ));
        let saved = &cache.read().unwrap()[&announcement.id];
        assert_eq!(saved.addresses.len(), 1);
        assert_eq!(saved.addresses[0].0.port(), 49123);
    }

    #[tokio::test]
    async fn discovery_keeps_reachable_interface_when_another_has_no_route() {
        let virtual_adapter = "192.168.1.255:47318".parse().unwrap();
        let wifi = "192.168.2.255:47318".parse().unwrap();
        let mut attempted = Vec::new();
        send_to_interfaces(&[virtual_adapter, wifi], |target| {
            attempted.push(target);
            std::future::ready(if target == virtual_adapter {
                Err(io::ErrorKind::NetworkUnreachable.into())
            } else {
                Ok(128)
            })
        })
        .await
        .unwrap();
        assert_eq!(attempted, [virtual_adapter, wifi]);

        let error = send_to_interfaces(&[virtual_adapter, wifi], |_| {
            std::future::ready(Err(io::ErrorKind::NetworkUnreachable.into()))
        })
        .await
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NetworkUnreachable);
    }
}
