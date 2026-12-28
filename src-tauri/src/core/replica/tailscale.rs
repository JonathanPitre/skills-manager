//! The user's other machines, as Tailscale lists them.

use std::collections::BTreeMap;
use std::net::ToSocketAddrs;
use std::process::Command;

use serde::{Deserialize, Serialize};

use super::remote::quiet;
use crate::core::host_process;

/// On the PATH, and where an app started from the desktop finds it too.
const PLACES: [&str; 5] = [
    "tailscale",
    "/usr/local/bin/tailscale",
    "/opt/homebrew/bin/tailscale",
    "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
    r"C:\Program Files\Tailscale\tailscale.exe",
];

#[derive(Debug, PartialEq, Serialize)]
pub struct Machine {
    pub name: String,
    pub address: String,
    pub os: String,
    pub online: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Status {
    #[serde(rename = "Self")]
    this: Node,
    peer: Option<BTreeMap<String, Node>>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct Node {
    #[serde(rename = "DNSName")]
    dns_name: String,
    #[serde(rename = "OS")]
    os: String,
    online: bool,
    #[serde(rename = "TailscaleIPs")]
    ips: Option<Vec<String>>,
    /// Only a VPN provider's exit node has one.
    location: Option<serde_json::Value>,
}

/// Empty without Tailscale.
pub fn machines() -> Vec<Machine> {
    let status = PLACES.iter().find_map(|place| {
        let mut cmd = Command::new(place);
        host_process::use_host_libraries(&mut cmd);
        // On macOS the same file is the app, and guesses which of the two to be.
        cmd.env("TAILSCALE_BE_CLI", "1");
        let out = quiet(cmd).args(["status", "--json"]).output().ok()?;
        serde_json::from_slice::<Status>(&out.stdout).ok()
    });
    status.map_or_else(Vec::new, |status| {
        // Its names can be off for the network, or for this machine alone.
        let named = (status.this.dns_name.as_str(), 22)
            .to_socket_addrs()
            .is_ok();
        list(status, named)
    })
}

fn list(status: Status, named: bool) -> Vec<Machine> {
    let peers = status.peer.unwrap_or_default().into_values();
    let mut machines: Vec<Machine> = peers
        .filter(|node| node.location.is_none())
        .filter(|node| ["linux", "windows", "macOS"].contains(&node.os.as_str()))
        .filter_map(|node| {
            let dns = node.dns_name.trim_end_matches('.');
            let ip = node.ips.unwrap_or_default().into_iter().next();
            let address = match named && !dns.is_empty() {
                true => dns.to_string(),
                false => ip?,
            };
            let name = dns.split('.').next().filter(|name| !name.is_empty());
            Some(Machine {
                name: name.unwrap_or(&address).to_string(),
                address,
                os: node.os,
                online: node.online,
            })
        })
        .collect();
    machines.sort_by(|a, b| (!a.online, &a.name).cmp(&(!b.online, &b.name)));
    machines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_computers_are_listed_and_the_offline_ones_last() {
        let status = |named| {
            let body = r#"{"Self": {"DNSName": "me.net.ts.net."}, "Peer": {
                "a": {"DNSName": "attic.net.ts.net.", "OS": "linux", "Online": false, "TailscaleIPs": ["100.0.0.1"]},
                "b": {"DNSName": "vps.net.ts.net.", "OS": "linux", "Online": true, "TailscaleIPs": ["100.0.0.2"]},
                "c": {"DNSName": "phone.net.ts.net.", "OS": "android", "Online": true, "TailscaleIPs": ["100.0.0.3"]},
                "d": {"DNSName": "exit.mullvad.ts.net.", "OS": "linux", "Online": true, "TailscaleIPs": ["100.0.0.4"], "Location": {"City": "Oslo"}}
            }}"#;
            let machines = list(serde_json::from_str(body).unwrap(), named);
            let shown = machines.into_iter().map(|m| (m.name, m.address, m.online));
            shown.collect::<Vec<_>>()
        };
        let row = |name: &str, address: &str, online| (name.into(), address.into(), online);
        assert_eq!(
            status(true),
            [
                row("vps", "vps.net.ts.net", true),
                row("attic", "attic.net.ts.net", false)
            ]
        );
        assert_eq!(status(false)[0], row("vps", "100.0.0.2", true));
    }
}
