// Additional terms apply to parts of this file: see ADDITIONAL-TERMS.md.

//! The Wi-Fi network we open for the WIFI_HOTSPOT upgrade when we receive; the
//! Linux counterpart of `hotspot_win.rs`.
//!
//! Opening it takes root, so the system unit `rquickshare-hotspot@<user>` from
//! `linux/hotspot/` does it, and a polkit rule lets the user at the computer
//! start and stop their own instance. This side starts the unit over the
//! system bus, waits for its start job, and reads the credentials it wrote.
//! The unit uses no network manager, so any of them can run beside it.

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail};
use dbus::message::MatchRule;
use dbus::nonblock::{Proxy, SyncConnection};
use futures::StreamExt;

const SYSTEMD: &str = "org.freedesktop.systemd1";
const SYSTEMD_PATH: &str = "/org/freedesktop/systemd1";
const MANAGER: &str = "org.freedesktop.systemd1.Manager";
const TEMPLATE: &str = "rquickshare-hotspot@.service";
/// Written by the unit before it reports ready, readable by its user only.
const NETWORK_FILE: &str = "/run/rquickshare-hotspot/network";
/// Stands in for a systemd that never answers. The unit's start is bounded by
/// its TimeoutStartSec and waited for as a JobRemoved signal.
const CALL_TIMEOUT: Duration = Duration::from_secs(10);

/// Credentials for the started network, mapped 1:1 to WifiHotspotCredentials.
#[derive(Debug, Clone)]
pub struct HotspotCredentials {
    pub ssid: String,
    pub passphrase: String,
    /// Our address on the network, where the peer connects.
    pub gateway: String,
}

/// Handle to a running network. Dropping it stops the unit, which closes it.
pub struct LinuxHotspot {
    conn: Arc<SyncConnection>,
    unit: String,
    /// The task that drives the bus connection, ended once the stop is sent.
    bus: tokio::task::JoinHandle<()>,
}

impl std::fmt::Debug for LinuxHotspot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinuxHotspot")
            .field("unit", &self.unit)
            .finish_non_exhaustive()
    }
}

/// A system bus connection and the task that drives it.
pub(super) fn system_bus(
) -> Result<(Arc<SyncConnection>, tokio::task::JoinHandle<()>), anyhow::Error> {
    let (resource, conn) = dbus_tokio::connection::new_system_sync()?;
    let bus = tokio::spawn(async move {
        let lost = resource.await;
        debug!("LinuxHotspot: system bus connection ended: {lost}");
    });
    Ok((conn, bus))
}

fn systemd(conn: &Arc<SyncConnection>) -> Proxy<'static, Arc<SyncConnection>> {
    Proxy::new(SYSTEMD, SYSTEMD_PATH, CALL_TIMEOUT, conn.clone())
}

/// Whether the unit is installed.
pub async fn hotspot_available() -> bool {
    let Ok((conn, bus)) = system_bus() else {
        return false;
    };
    let state: Result<(String,), dbus::Error> = systemd(&conn)
        .method_call(MANAGER, "GetUnitFileState", (TEMPLATE,))
        .await;
    bus.abort();
    match state {
        Ok((state,)) => state != "masked",
        Err(e) => {
            debug!("LinuxHotspot: {TEMPLATE} is not available: {e}");
            false
        }
    }
}

/// The unit for `user`. Plain names only: polkit compares the instance name
/// verbatim, and systemd would escape anything else.
fn unit_for(user: &str) -> Option<String> {
    let plain = !user.is_empty()
        && user.len() <= 32
        && !user.starts_with('-')
        && user
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    plain.then(|| format!("rquickshare-hotspot@{user}.service"))
}

impl LinuxHotspot {
    /// Open the network for this user and return its credentials once it is up.
    pub async fn start() -> Result<(Self, HotspotCredentials), anyhow::Error> {
        let user = std::env::var("USER").map_err(|_| anyhow!("USER is not set"))?;
        let unit = unit_for(&user).ok_or_else(|| anyhow!("unsupported user name {user:?}"))?;

        let (conn, bus) = system_bus()?;
        let hotspot = Self { conn, unit, bus };
        // Dropping `hotspot` from here on stops the unit, also on failure.
        hotspot.start_unit().await?;
        let creds = read_credentials()?;
        Ok((hotspot, creds))
    }

    /// Start the unit and wait for systemd to finish the job.
    async fn start_unit(&self) -> Result<(), anyhow::Error> {
        let systemd = systemd(&self.conn);
        // systemd sends job signals only to clients that subscribed.
        systemd
            .method_call::<(), _, _, _>(MANAGER, "Subscribe", ())
            .await?;
        // Matched before the job exists, so its end can't be missed.
        let (signal, mut jobs) = self
            .conn
            .add_match(MatchRule::new_signal(MANAGER, "JobRemoved"))
            .await?
            .stream::<(u32, dbus::Path<'static>, String, String)>();

        let started: Result<(dbus::Path<'static>,), dbus::Error> = systemd
            .method_call(MANAGER, "StartUnit", (self.unit.as_str(), "replace"))
            .await;
        let result = match started {
            Ok((job,)) => loop {
                match jobs.next().await {
                    Some((_, (_, path, _, result))) if path == job => break Ok(result),
                    Some(_) => continue,
                    None => break Err(anyhow!("lost the system bus while starting {}", self.unit)),
                }
            },
            Err(e) => Err(e.into()),
        };
        if let Err(e) = self.conn.remove_match(signal.token()).await {
            debug!("LinuxHotspot: removing the JobRemoved match: {e}");
        }

        match result?.as_str() {
            "done" => Ok(()),
            // "failed", "timeout", "dependency" ...: the journal has why.
            other => bail!(
                "{} did not start ({other}); see journalctl -u {}",
                self.unit,
                self.unit
            ),
        }
    }
}

/// The credentials the unit wrote before reporting ready. A few bytes on a
/// tmpfs, so a blocking read is fine.
fn read_credentials() -> Result<HotspotCredentials, anyhow::Error> {
    let text = std::fs::read_to_string(NETWORK_FILE)?;
    parse_credentials(&text).ok_or_else(|| anyhow!("{NETWORK_FILE} is not as expected"))
}

/// Three lines: SSID, passphrase, gateway, checked against WPA2's limits; a bad
/// value would only show as a phone that silently fails to join.
fn parse_credentials(text: &str) -> Option<HotspotCredentials> {
    let mut lines = text.lines();
    let ssid = lines.next()?;
    let passphrase = lines.next()?;
    let gateway: Ipv4Addr = lines.next()?.parse().ok()?;
    let ssid_ok = (1..=32).contains(&ssid.len());
    let passphrase_ok =
        (8..=63).contains(&passphrase.len()) && passphrase.bytes().all(|b| b.is_ascii_graphic());
    (ssid_ok && passphrase_ok).then(|| HotspotCredentials {
        ssid: ssid.to_string(),
        passphrase: passphrase.to_string(),
        gateway: gateway.to_string(),
    })
}

impl Drop for LinuxHotspot {
    fn drop(&mut self) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            warn!(
                "LinuxHotspot: no runtime to stop {}; it closes itself within the hour",
                self.unit
            );
            return;
        };
        let conn = self.conn.clone();
        let unit = std::mem::take(&mut self.unit);
        let bus = self.bus.abort_handle();
        runtime.spawn(async move {
            let stopped: Result<(dbus::Path<'static>,), dbus::Error> = systemd(&conn)
                .method_call(MANAGER, "StopUnit", (unit.as_str(), "replace"))
                .await;
            match stopped {
                Ok(_) => info!("LinuxHotspot: closed the network ({unit})"),
                Err(e) => warn!("LinuxHotspot: could not stop {unit}: {e}"),
            }
            bus.abort();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_as_the_unit_writes_them() {
        let creds = parse_credentials("DIRECT-rqAb3d\nk7Hq2mPx9RzLw4Ns\n192.168.49.1\n").unwrap();
        assert_eq!(creds.ssid, "DIRECT-rqAb3d");
        assert_eq!(creds.passphrase, "k7Hq2mPx9RzLw4Ns");
        assert_eq!(creds.gateway, "192.168.49.1");
    }

    #[test]
    fn credentials_that_wpa2_or_the_frame_cant_carry() {
        // Too short a passphrase, an SSID over 32 bytes, a gateway that isn't
        // an address, and a file cut short.
        assert!(parse_credentials("ssid\nshort\n192.168.49.1\n").is_none());
        assert!(parse_credentials(&format!(
            "{}\nk7Hq2mPx9RzLw4Ns\n192.168.49.1\n",
            "s".repeat(33)
        ))
        .is_none());
        assert!(parse_credentials("ssid\nk7Hq2mPx9RzLw4Ns\nhost\n").is_none());
        assert!(parse_credentials("ssid\nk7Hq2mPx9RzLw4Ns\n").is_none());
    }

    #[test]
    fn units_only_for_plain_user_names() {
        assert_eq!(
            unit_for("kernel_user-1").as_deref(),
            Some("rquickshare-hotspot@kernel_user-1.service")
        );
        assert!(unit_for("").is_none());
        assert!(unit_for("-rf").is_none());
        assert!(unit_for("a.b").is_none());
        assert!(unit_for("a@b").is_none());
        assert!(unit_for("a\\x2d").is_none());
    }
}
