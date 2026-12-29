// Additional terms apply to parts of this file: see ADDITIONAL-TERMS.md.

//! Joining the phone's access point through iwd, for the WIFI_HOTSPOT upgrade
//! when we send. The Linux counterpart of `wifi_join_win.rs`.
//!
//! Scan until the network is listed, connect with the password supplied by an
//! agent of our own, and forget the network afterwards, which disconnects and
//! lets iwd autoconnect back. With one station per card, the computer is off
//! its own network for the transfer. Not used when NetworkManager runs, since
//! it may drive iwd itself.

use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail};
use dbus::arg::{prop_cast, PropMap};
use dbus::channel::{MatchingReceiver, Sender};
use dbus::message::MatchRule;
use dbus::nonblock::stdintf::org_freedesktop_dbus::Properties;
use dbus::nonblock::{Proxy, SyncConnection};
use dbus::strings::ErrorName;
use dbus::{Message, Path};
use futures::StreamExt;
use tokio_util::sync::CancellationToken;

use super::hotspot_linux::system_bus;

const IWD: &str = "net.connman.iwd";
const IWD_ROOT: &str = "/net/connman/iwd";
const STATION: &str = "net.connman.iwd.Station";
const NETWORK: &str = "net.connman.iwd.Network";
const KNOWN_NETWORK: &str = "net.connman.iwd.KnownNetwork";
const AGENT_MANAGER: &str = "net.connman.iwd.AgentManager";
const AGENT: &str = "net.connman.iwd.Agent";
const AGENT_PATH: &str = "/dev/mandre/rquickshare/IwdAgent";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const OBJECT_MANAGER: &str = "org.freedesktop.DBus.ObjectManager";
const BUS: &str = "org.freedesktop.DBus";
const NETWORK_MANAGER: &str = "org.freedesktop.NetworkManager";

/// Stands in for an iwd that never answers a call it answers at once.
const CALL_TIMEOUT: Duration = Duration::from_secs(10);
/// iwd answers Connect when connected (addresses included, when it configures
/// them) or when its own timeouts give up; this covers an iwd that never does.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(60);

type Objects = HashMap<Path<'static>, HashMap<String, PropMap>>;

/// The network a join connected to, so cleanup leaves exactly that.
#[derive(Debug, Clone)]
pub struct JoinedAp {
    ssid: String,
    /// The profile iwd made on connecting. Forgetting it disconnects and keeps
    /// a throwaway SSID out of the user's known networks.
    known_network: Option<Path<'static>>,
    /// Disconnected instead when the profile was already the user's.
    station: Path<'static>,
}

fn proxy(
    conn: &Arc<SyncConnection>,
    path: Path<'static>,
    timeout: Duration,
) -> Proxy<'static, Arc<SyncConnection>> {
    Proxy::new(IWD, path, timeout, conn.clone())
}

fn bus_daemon(conn: &Arc<SyncConnection>) -> Proxy<'static, Arc<SyncConnection>> {
    Proxy::new(BUS, "/org/freedesktop/DBus", CALL_TIMEOUT, conn.clone())
}

async fn has_owner(conn: &Arc<SyncConnection>, name: &str) -> bool {
    let owned: Result<(bool,), dbus::Error> = bus_daemon(conn)
        .method_call(BUS, "NameHasOwner", (name,))
        .await;
    owned.is_ok_and(|(owned,)| owned)
}

async fn objects(conn: &Arc<SyncConnection>) -> Result<Objects, dbus::Error> {
    let (objects,): (Objects,) = proxy(conn, Path::from("/"), CALL_TIMEOUT)
        .method_call(OBJECT_MANAGER, "GetManagedObjects", ())
        .await?;
    Ok(objects)
}

/// iwd's first station. With several cards the transfer stays on Bluetooth if
/// this one can't see the phone.
fn station(objects: &Objects) -> Option<Path<'static>> {
    let mut stations: Vec<_> = objects
        .iter()
        .filter(|(_, interfaces)| interfaces.contains_key(STATION))
        .map(|(path, _)| path.clone())
        .collect();
    stations.sort();
    stations.into_iter().next()
}

/// The network called `ssid` that `station` sees, with the profile iwd has
/// for it, if any.
fn find_network(
    objects: &Objects,
    station: &Path<'static>,
    ssid: &str,
) -> Option<(Path<'static>, Option<Path<'static>>)> {
    objects.iter().find_map(|(path, interfaces)| {
        let network = interfaces.get(NETWORK)?;
        let name: &String = prop_cast(network, "Name")?;
        let device: &Path<'static> = prop_cast(network, "Device")?;
        let kind: &String = prop_cast(network, "Type")?;
        (name == ssid && device == station && kind == "psk").then(|| {
            let known: Option<&Path<'static>> = prop_cast(network, "KnownNetwork");
            (path.clone(), known.cloned())
        })
    })
}

/// Whether iwd runs, drives Wi-Fi on its own, and has a station to join with.
pub async fn wifi_join_available() -> bool {
    let Ok((conn, bus)) = system_bus() else {
        return false;
    };
    let available = has_owner(&conn, IWD).await
        && !has_owner(&conn, NETWORK_MANAGER).await
        && objects(&conn).await.is_ok_and(|o| station(&o).is_some());
    bus.abort();
    available
}

/// Connect to `ssid` with `password`. Returns once connected, failed, or
/// `cancel` fired; a join that lands after `cancel` is undone first.
pub async fn join(
    ssid: &str,
    password: &str,
    cancel: CancellationToken,
) -> Result<JoinedAp, anyhow::Error> {
    let (conn, bus) = system_bus()?;
    let joined = join_on(&conn, ssid, password, &cancel).await;
    let joined = match joined {
        Ok(joined) if cancel.is_cancelled() => {
            info!("WifiJoin: joined {ssid} after the transfer ended; leaving it");
            leave(&conn, &joined).await;
            Err(anyhow!("the transfer ended during the join"))
        }
        other => other,
    };
    bus.abort();
    joined
}

async fn join_on(
    conn: &Arc<SyncConnection>,
    ssid: &str,
    password: &str,
    cancel: &CancellationToken,
) -> Result<JoinedAp, anyhow::Error> {
    let station = station(&objects(conn).await?).ok_or_else(|| anyhow!("iwd has no station"))?;
    let (network, known_before) = scan_for(conn, &station, ssid, cancel).await?;
    if known_before.is_some() {
        info!("WifiJoin: {ssid} is a known network; it stays known afterwards");
    }

    let (iwd,): (String,) = bus_daemon(conn)
        .method_call(BUS, "GetNameOwner", (IWD,))
        .await?;
    let agent = register_agent(conn, iwd, network.clone(), password.to_string()).await?;
    let connected: Result<(), dbus::Error> = tokio::select! {
        r = proxy(conn, network.clone(), CONNECT_TIMEOUT).method_call(NETWORK, "Connect", ()) => r,
        _ = cancel.cancelled() => Err(dbus::Error::new_custom("net.connman.iwd.Aborted", "the transfer ended")),
    };
    unregister_agent(conn, agent).await;
    if let Err(e) = connected {
        // An abandoned Connect may still land.
        if cancel.is_cancelled() {
            disconnect(conn, &station).await;
        }
        bail!("could not connect to {ssid}: {e}");
    }
    info!("WifiJoin: connected to {ssid}");

    let known_network = match known_before {
        Some(_) => None,
        None => new_profile(conn, network, ssid).await,
    };
    Ok(JoinedAp {
        ssid: ssid.to_string(),
        known_network,
        station,
    })
}

/// Scan until `station` lists `ssid`, returning the network and the profile
/// iwd already has for it, if any.
async fn scan_for(
    conn: &Arc<SyncConnection>,
    station: &Path<'static>,
    ssid: &str,
    cancel: &CancellationToken,
) -> Result<(Path<'static>, Option<Path<'static>>), anyhow::Error> {
    // Matched before the first scan, so its end can't be missed.
    let (signal, mut changes) = conn
        .add_match(
            MatchRule::new_signal(PROPERTIES, "PropertiesChanged").with_path(station.clone()),
        )
        .await?
        .stream::<(String, PropMap, Vec<String>)>();
    let found = async {
        loop {
            if let Some(found) = find_network(&objects(conn).await?, station, ssid) {
                return Ok(found);
            }
            let scan: Result<(), dbus::Error> = proxy(conn, station.clone(), CALL_TIMEOUT)
                .method_call(STATION, "Scan", ())
                .await;
            match scan {
                // Busy: a scan is running, and its end is waited for the same way.
                Err(e) if e.name() != Some("net.connman.iwd.Busy") => {
                    bail!("could not scan for {ssid}: {e}")
                }
                _ => debug!("WifiJoin: scanning for {ssid}"),
            }
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => bail!("the transfer ended before {ssid} showed up"),
                    change = changes.next() => match change {
                        Some((_, (interface, changed, _)))
                            if interface == STATION
                                && prop_cast::<bool>(&changed, "Scanning") == Some(&false) => break,
                        Some(_) => {}
                        None => bail!("lost the system bus while scanning"),
                    },
                }
            }
        }
    }
    .await;
    if let Err(e) = conn.remove_match(signal.token()).await {
        debug!("WifiJoin: removing the scan match: {e}");
    }
    found
}

/// The profile iwd made for `network` on connecting, kept from autoconnecting
/// until it is forgotten, so a dropped link doesn't pull the computer back.
async fn new_profile(
    conn: &Arc<SyncConnection>,
    network: Path<'static>,
    ssid: &str,
) -> Option<Path<'static>> {
    let known: Result<Path<'static>, dbus::Error> = proxy(conn, network, CALL_TIMEOUT)
        .get(NETWORK, "KnownNetwork")
        .await;
    match known {
        Ok(path) => {
            if let Err(e) = proxy(conn, path.clone(), CALL_TIMEOUT)
                .set(KNOWN_NETWORK, "AutoConnect", false)
                .await
            {
                debug!("WifiJoin: could not turn off autoconnect for {ssid}: {e}");
            }
            Some(path)
        }
        Err(e) => {
            warn!("WifiJoin: no profile for {ssid} to forget afterwards: {e}");
            None
        }
    }
}

async fn disconnect(conn: &Arc<SyncConnection>, station: &Path<'static>) {
    let done: Result<(), dbus::Error> = proxy(conn, station.clone(), CALL_TIMEOUT)
        .method_call(STATION, "Disconnect", ())
        .await;
    if let Err(e) = done {
        debug!("WifiJoin: disconnecting: {e}");
    }
}

/// Supply `password` for `network` when iwd asks. iwd asks the agent of the
/// caller of Connect, so the user's own agent is untouched. Anyone but iwd, or
/// a request for another network, is refused.
async fn register_agent(
    conn: &Arc<SyncConnection>,
    iwd: String,
    network: Path<'static>,
    password: String,
) -> Result<dbus::channel::Token, anyhow::Error> {
    let rule = MatchRule::new_method_call()
        .with_path(Path::from(AGENT_PATH))
        .with_interface(AGENT);
    let token = conn.start_receive(
        rule,
        Box::new(move |msg: Message, conn: &SyncConnection| {
            if conn
                .send(agent_reply(&msg, &iwd, &network, &password))
                .is_err()
            {
                warn!("WifiJoin: could not answer iwd's {:?}", msg.member());
            }
            true
        }),
    );
    let registered: Result<(), dbus::Error> = proxy(conn, Path::from(IWD_ROOT), CALL_TIMEOUT)
        .method_call(AGENT_MANAGER, "RegisterAgent", (Path::from(AGENT_PATH),))
        .await;
    if let Err(e) = registered {
        conn.stop_receive(token);
        bail!("could not register with iwd as its agent: {e}");
    }
    Ok(token)
}

async fn unregister_agent(conn: &Arc<SyncConnection>, token: dbus::channel::Token) {
    let unregistered: Result<(), dbus::Error> = proxy(conn, Path::from(IWD_ROOT), CALL_TIMEOUT)
        .method_call(AGENT_MANAGER, "UnregisterAgent", (Path::from(AGENT_PATH),))
        .await;
    if let Err(e) = unregistered {
        debug!("WifiJoin: unregistering the agent: {e}");
    }
    conn.stop_receive(token);
}

fn agent_reply(msg: &Message, iwd: &str, network: &Path<'static>, password: &str) -> Message {
    let from_iwd = msg.sender().is_some_and(|s| &*s == iwd);
    let asked_for = msg.read1::<Path<'static>>().ok();
    match msg.member().as_deref() {
        Some("RequestPassphrase") if from_iwd && asked_for.as_ref() == Some(network) => {
            msg.method_return().append1(password)
        }
        Some("Release" | "Cancel") if from_iwd => msg.method_return(),
        _ => msg.error(
            &ErrorName::from("net.connman.iwd.Agent.Error.Canceled"),
            c"rquickshare answers only for the network it is joining",
        ),
    }
}

/// Forget the profile the join made, which disconnects, or disconnect when the
/// profile was the user's.
async fn leave(conn: &Arc<SyncConnection>, joined: &JoinedAp) {
    let Some(known) = &joined.known_network else {
        disconnect(conn, &joined.station).await;
        return;
    };
    let forgot: Result<(), dbus::Error> = proxy(conn, known.clone(), CALL_TIMEOUT)
        .method_call(KNOWN_NETWORK, "Forget", ())
        .await;
    match forgot {
        Ok(()) => info!("WifiJoin: left {}", joined.ssid),
        Err(e) => warn!("WifiJoin: could not leave {}: {e}", joined.ssid),
    }
}

/// Leave the phone's network; iwd then autoconnects to the user's own.
pub async fn wifi_disconnect(joined: JoinedAp) {
    match system_bus() {
        Ok((conn, bus)) => {
            leave(&conn, &joined).await;
            bus.abort();
        }
        Err(e) => warn!("WifiJoin: no system bus to leave {}: {e}", joined.ssid),
    }
}

fn same_slash_24(a: Ipv4Addr, b: Ipv4Addr) -> bool {
    a.octets()[..3] == b.octets()[..3]
}

/// Whether we hold an address in `gateway`'s /24, where the phone's DHCP
/// server hands them out.
fn on_subnet_of(gateway: Ipv4Addr) -> bool {
    if_addrs::get_if_addrs().is_ok_and(|interfaces| {
        interfaces.iter().any(|i| match i.ip() {
            std::net::IpAddr::V4(v4) => same_slash_24(v4, gateway),
            std::net::IpAddr::V6(_) => false,
        })
    })
}

/// Wait for an address on the phone's subnet. iwd with
/// `EnableNetworkConfiguration` has one when Connect returns; otherwise each
/// PropertiesChanged on the system bus (iwd, systemd-networkd) prompts another
/// look. Unbounded: the upgrade task waiting here ends with the transfer.
/// False only when nothing can be watched.
pub async fn wait_for_route(gateway: Ipv4Addr) -> bool {
    if on_subnet_of(gateway) {
        return true;
    }
    let Ok((conn, bus)) = system_bus() else {
        return on_subnet_of(gateway);
    };
    let watched = conn
        .add_match(MatchRule::new_signal(PROPERTIES, "PropertiesChanged"))
        .await;
    let found = match watched {
        Ok(watch) => {
            let (watch, mut changes) = watch.msg_stream();
            // Registered before this look, so a change in between still wakes it.
            let mut found = on_subnet_of(gateway);
            while !found && changes.next().await.is_some() {
                found = on_subnet_of(gateway);
            }
            if let Err(e) = conn.remove_match(watch.token()).await {
                debug!("WifiJoin: removing the address watch: {e}");
            }
            found
        }
        Err(e) => {
            debug!("WifiJoin: cannot watch for an address: {e}");
            on_subnet_of(gateway)
        }
    };
    bus.abort();
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn network(
        name: &str,
        device: &str,
        kind: &str,
        known: Option<&str>,
    ) -> HashMap<String, PropMap> {
        use dbus::arg::{RefArg, Variant};
        let mut props: PropMap = HashMap::new();
        props.insert(
            "Name".into(),
            Variant(Box::new(name.to_string()) as Box<dyn RefArg>),
        );
        props.insert(
            "Device".into(),
            Variant(Box::new(Path::from(device.to_string())) as Box<dyn RefArg>),
        );
        props.insert(
            "Type".into(),
            Variant(Box::new(kind.to_string()) as Box<dyn RefArg>),
        );
        if let Some(known) = known {
            props.insert(
                "KnownNetwork".into(),
                Variant(Box::new(Path::from(known.to_string())) as Box<dyn RefArg>),
            );
        }
        HashMap::from([(NETWORK.to_string(), props)])
    }

    #[test]
    fn finds_the_phones_network_on_our_station_only() {
        let station = Path::from("/net/connman/iwd/0/5");
        let objects: Objects = HashMap::from([
            (
                Path::from("/net/connman/iwd/0/5/a_psk"),
                network("DIRECT-rqAb", "/net/connman/iwd/0/5", "psk", None),
            ),
            // The same name on another card, and an open network.
            (
                Path::from("/net/connman/iwd/1/7/a_psk"),
                network("DIRECT-xy", "/net/connman/iwd/1/7", "psk", None),
            ),
            (
                Path::from("/net/connman/iwd/0/5/b_open"),
                network("DIRECT-xy", "/net/connman/iwd/0/5", "open", None),
            ),
        ]);
        let (path, known) = find_network(&objects, &station, "DIRECT-rqAb").expect("found");
        assert_eq!(path, Path::from("/net/connman/iwd/0/5/a_psk"));
        assert!(known.is_none());
        assert!(find_network(&objects, &station, "DIRECT-xy").is_none());
    }

    #[test]
    fn a_network_with_a_profile_says_so() {
        let station = Path::from("/net/connman/iwd/0/5");
        let objects: Objects = HashMap::from([(
            Path::from("/net/connman/iwd/0/5/a_psk"),
            network(
                "Home",
                "/net/connman/iwd/0/5",
                "psk",
                Some("/net/connman/iwd/486f6d65_psk"),
            ),
        )]);
        let (_, known) = find_network(&objects, &station, "Home").expect("found");
        assert_eq!(known, Some(Path::from("/net/connman/iwd/486f6d65_psk")));
    }

    #[test]
    fn the_phones_subnet_is_its_gateways_slash_24() {
        let gateway = Ipv4Addr::new(192, 168, 49, 1);
        assert!(same_slash_24(Ipv4Addr::new(192, 168, 49, 10), gateway));
        assert!(!same_slash_24(Ipv4Addr::new(192, 168, 1, 39), gateway));
    }
}
