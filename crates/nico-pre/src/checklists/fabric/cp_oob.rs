/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 * http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

//! `fabric.cp-oob.addresses`: what answers in the control-plane OOB prefixes is what the site
//! definition states there: each site controller's host BMC at `bmc`, its DPU's BMC at `dpuBmc`
//! and its DPU's OS at `dpuSsh`.
//!
//! These addresses can change when a controller reboots, and a site definition that still holds
//! the old ones sends every check that reads a DPU to the wrong place. By hand this is found with
//! a ping sweep of the prefix and a look at Redfish on each address that answers. The check does
//! the same from this host with one `python3` program: for every address of each prefix in
//! `network.segments.controlPlaneOob` (and each stated address outside them) it connects to the
//! SSH port and to the HTTPS port, and where HTTPS answers it reads the Redfish service root,
//! `/redfish/v1`, which the protocol serves without a login. No login is made anywhere.
//!
//! What an address is: a host BMC when the service root's `Vendor` is not Nvidia; a DPU's BMC
//! when it is Nvidia and the `Product` names BlueField, or there is no `Product` and the root says
//! BlueField anywhere. An address where SSH answers and there is no Redfish is a DPU's OS or the
//! prefix's gateway, which look alike from outside. The gateway is not taken from the site
//! definition, which is what is being verified: the check logs in to each DPU's OS at its stated
//! `dpuSsh`, as the other checks do, and asks it which next hop it uses to reach this host. That
//! is the gateway of its prefix, and the stated gateway is compared with it. In a prefix where no
//! DPU can be logged in to, the gateway stays unknown and an SSH-only address is reported as one
//! or the other. An SSH-only address that is not the gateway and was not logged in to is
//! reported by what was seen there, SSH and no Redfish: it is not said to be a DPU's OS. The
//! kind of a device is established, not which server it belongs to.

use std::net::IpAddr;
use std::time::Duration;

use eyre::eyre;
use ipnet::IpNet;

use super::frr;
use crate::harness::{Ctx, Outcome};
use crate::probe::{self, RunError, Runner, Target};
use crate::sitedef::{Segment, SiteController, SiteDef};

const SSH_PORT: u16 = 22;
const HTTPS_PORT: u16 = 443;

/// The longest prefix swept is a /24: 254 addresses. A larger one is named and not swept.
const MOST_ADDRESSES: usize = 256;

/// How many addresses the program asks at once.
const AT_ONCE: usize = 32;

/// The program this host runs: its arguments are the SSH port, the HTTPS port and the addresses,
/// parsed by the caller, and it prints one JSON object per address, in their order.
const PROGRAM: &str = "import http.client, json, socket, ssl, sys
from concurrent.futures import ThreadPoolExecutor
ssh_port, https_port = int(sys.argv[1]), int(sys.argv[2])
def connect(addr, port):
    try:
        return socket.create_connection((addr, port), timeout=2)
    except OSError:
        return None
def look(addr):
    out = {\"address\": addr, \"ssh\": False, \"banner\": \"\", \"redfish\": \"closed\"}
    s = connect(addr, ssh_port)
    if s:
        out[\"ssh\"] = True
        try:
            s.settimeout(2)
            out[\"banner\"] = s.recv(255).decode(\"ascii\", \"replace\").strip().splitlines()[0][:80]
        except Exception:
            pass
        s.close()
    s = connect(addr, https_port)
    if s:
        s.close()
        try:
            ctx = ssl.create_default_context()
            ctx.check_hostname = False
            ctx.verify_mode = ssl.CERT_NONE
            status, body = 0, b\"\"
            for path in (\"/redfish/v1/\", \"/redfish/v1\"):
                c = http.client.HTTPSConnection(addr, https_port, timeout=5, context=ctx)
                c.request(\"GET\", path, headers={\"Accept\": \"application/json\"})
                r = c.getresponse()
                status, body = r.status, r.read(1 << 20)
                c.close()
                if status == 200:
                    break
            if status != 200:
                out[\"redfish\"] = \"HTTP %d\" % status
            else:
                text = body.decode(\"utf-8\", \"replace\")
                root = json.loads(text)
                out[\"vendor\"] = root.get(\"Vendor\")
                out[\"product\"] = root.get(\"Product\")
                out[\"bluefield\"] = \"bluefield\" in text.lower()
                out[\"redfish\"] = \"ok\"
        except Exception as e:
            out[\"redfish\"] = \"error: \" + str(e).replace(\"\\n\", \" \")[:120]
    return out
with ThreadPoolExecutor(max_workers=int(sys.argv[3])) as pool:
    for o in pool.map(look, sys.argv[4:]):
        print(json.dumps(o))
";

const FIX_STATED: &str = "correct `bmc`, `dpuBmc` or `dpuSsh` of that site controller in the \
                          site definition to the address the device has now, or give the device \
                          its stated address back (an address that is reserved or static stays \
                          across reboots)";
const FIX_SILENT: &str = "for a device that answers nowhere in its prefix: its cable, switch port \
                          and VLAN (`fabric.dpu.reach` says which for a DPU)";
const FIX_PREFIX: &str = "add the prefix and its gateway to `network.segments.controlPlaneOob`";
const FIX_UNSTATED: &str = "state the device for its site controller, or find out what it is: a \
                            control-plane OOB prefix holds the site controllers' BMCs, their \
                            DPUs and the gateway";

const FIX_GATEWAY: &str = "correct `gateway` of that prefix in `network.segments.controlPlaneOob`";
const FIX_UNTOLD: &str = "make a DPU of that prefix answer at its `dpuSsh` and accept the login, \
                          so that the gateway can be found and the two told apart";

/// What a DPU's OS is asked once logged in: whether it is a BlueField (its release file, or its
/// OOB interface), and the route it takes back to the host that logged in. A DPU keeps its OOB
/// interface in a management VRF, whose table a plain lookup does not read: the route is asked
/// for through the interface the session arrived on, and again in the VRF that interface belongs
/// to.
const DPU_SCRIPT: &str = r#"echo '@@nico-pre:dpu@@'
if [ -e /etc/mlnx-release ] || ip link show oob_net0 >/dev/null 2>&1; then echo yes; else echo no; fi
c=${SSH_CONNECTION%% *}
s=$(echo "$SSH_CONNECTION" | cut -d' ' -f3)
dev=$(ip -o addr show to "$s" 2>/dev/null | awk '{print $2; exit}')
m=$(ip -o link show dev "$dev" 2>/dev/null | sed -n 's/.* master \([^ ]*\).*/\1/p')
echo '@@nico-pre:route@@'
if [ -n "$dev" ]; then ip route get "$c" oif "$dev" 2>&1; else ip route get "$c" 2>&1; fi
echo '@@nico-pre:vrfroute@@'
if [ -n "$m" ]; then ip route get "$c" vrf "$m" 2>&1; fi
true
"#;

pub(super) fn run(ctx: &Ctx) -> eyre::Result<Outcome> {
    check(ctx.sd, &probe::shared(), &Target::Local)
}

/// What the Redfish port of an address showed.
#[derive(Debug, Clone, PartialEq)]
enum Redfish {
    /// The HTTPS port does not answer.
    Closed,
    /// The service root, with what it says of the maker and the product, and whether it says
    /// BlueField anywhere.
    Root {
        vendor: Option<String>,
        product: Option<String>,
        bluefield: bool,
    },
    /// The port answers and gave no service root, with why.
    NoRoot(String),
}

/// What the program saw at one address.
#[derive(Debug, Clone, PartialEq)]
struct Seen {
    address: IpAddr,
    ssh: bool,
    /// The line an SSH server sends first, which names its software; empty when none came.
    banner: String,
    redfish: Redfish,
}

impl Seen {
    fn answers(&self) -> bool {
        self.ssh || self.redfish != Redfish::Closed
    }
}

/// What an address that answers is.
#[derive(Debug, Clone, PartialEq)]
enum Kind {
    Gateway,
    /// A host BMC, with its maker.
    HostBmc(String),
    DpuBmc,
    /// A machine that said it is a DPU when logged in to.
    DpuOs,
    /// SSH answers and there is no Redfish, and the gateway of the prefix is not known: a DPU's
    /// OS or the gateway.
    SshOnly,
    /// SSH answers and there is no Redfish, and the gateway of the prefix is another address.
    /// Nothing was logged in to here, so what it is was not established.
    SshNotGateway,
    /// Something else, described.
    Unknown(String),
}

impl Kind {
    fn text(&self) -> String {
        match self {
            Kind::Gateway => "the gateway".to_string(),
            Kind::HostBmc(vendor) => format!("a host BMC ({vendor})"),
            Kind::DpuBmc => "a DPU's BMC".to_string(),
            Kind::DpuOs => "a DPU's OS".to_string(),
            Kind::SshNotGateway => "an SSH server with no Redfish".to_string(),
            Kind::SshOnly => {
                "an SSH server with no Redfish (a DPU's OS or the gateway)".to_string()
            }
            Kind::Unknown(what) => what.clone(),
        }
    }
}

/// What the site definition states at an address.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Role {
    HostBmc,
    DpuBmc,
    DpuOs,
}

impl Role {
    fn key(self) -> &'static str {
        match self {
            Role::HostBmc => "bmc",
            Role::DpuBmc => "dpuBmc",
            Role::DpuOs => "dpuSsh",
        }
    }

    fn is(self, kind: &Kind) -> bool {
        matches!(
            (self, kind),
            (Role::HostBmc, Kind::HostBmc(_))
                | (Role::DpuBmc, Kind::DpuBmc)
                | (Role::DpuOs, Kind::DpuOs | Kind::SshNotGateway)
        )
    }

    /// The role as a device, for a sentence: "answers as a DPU's BMC".
    fn device(self) -> &'static str {
        match self {
            Role::HostBmc => "a host BMC",
            Role::DpuBmc => "a DPU's BMC",
            Role::DpuOs => "a DPU's OS",
        }
    }
}

/// What the address is by what it answers, or nothing when it does not answer. SSH with no
/// Redfish is [`Kind::SshOnly`] here: the caller tells a DPU's OS from the gateway. An address
/// whose service root names no maker cannot be told, and is an error.
fn classify(seen: &Seen) -> Result<Option<Kind>, String> {
    if !seen.answers() {
        return Ok(None);
    }
    Ok(Some(match &seen.redfish {
        Redfish::Root { vendor: None, .. } => {
            return Err(format!(
                "{}: its Redfish service root (`/redfish/v1`) has no `Vendor`",
                seen.address
            ));
        }
        Redfish::Root {
            vendor: Some(vendor),
            product,
            bluefield,
        } => {
            let names_bluefield = |text: &str| text.to_ascii_lowercase().contains("bluefield");
            if !vendor.to_ascii_lowercase().contains("nvidia") {
                Kind::HostBmc(vendor.clone())
            } else if product.as_deref().is_some_and(names_bluefield)
                || (product.is_none() && *bluefield)
            {
                Kind::DpuBmc
            } else {
                Kind::Unknown(format!(
                    "an Nvidia BMC that does not name BlueField (Product: {})",
                    product.as_deref().unwrap_or("none")
                ))
            }
        }
        Redfish::NoRoot(why) => Kind::Unknown(format!(
            "something on port {HTTPS_PORT} with no Redfish service root ({why})"
        )),
        Redfish::Closed => Kind::SshOnly,
    }))
}

/// What a machine said once logged in at a stated `dpuSsh`.
#[derive(Debug, PartialEq)]
struct DpuSays {
    /// Whether it is a BlueField DPU.
    is_dpu: bool,
    /// The next hop of its route back to this host, when the route has one.
    next_hop: Option<IpAddr>,
    /// What it printed for that route, for a result that has no next hop to show.
    route: String,
}

/// The next hop in what `ip route get` printed: the address after `via` (after `via inet6` for an
/// IPv6 next hop of an IPv4 route).
fn next_hop(route: &str) -> Option<IpAddr> {
    let mut words = route.split_whitespace().skip_while(|w| *w != "via").skip(1);
    match words.next()? {
        "inet6" | "inet" => words.next()?.parse().ok(),
        address => address.parse().ok(),
    }
}

/// Logs in at `target` and asks; an error is why the login or the read failed.
fn ask_dpu(runner: &Runner, target: &Target) -> Result<DpuSays, String> {
    let sections = frr::read(runner, target, DPU_SCRIPT)?;
    let is_dpu = match sections.get("dpu").unwrap_or_default().trim() {
        "yes" => true,
        "no" => false,
        other => return Err(format!("it printed `{other}` for what it is")),
    };
    // The lookup through the interface first, then the one in its VRF: the first that names a
    // next hop.
    let printed: Vec<&str> = ["route", "vrfroute"]
        .iter()
        .map(|label| sections.get(label).unwrap_or_default().trim())
        .filter(|text| !text.is_empty())
        .collect();
    Ok(DpuSays {
        is_dpu,
        next_hop: printed.iter().find_map(|text| next_hop(text)),
        route: printed
            .first()
            .and_then(|text| text.lines().next())
            .unwrap_or("it printed no route")
            .to_string(),
    })
}

/// How long the program may take for `n` addresses: each batch of [`AT_ONCE`] may wait for two
/// connections and a slow service root.
fn deadline(n: usize) -> Duration {
    Duration::from_secs(20 + 10 * n.div_ceil(AT_ONCE) as u64)
}

/// Reads one line of the program.
fn parse_line(line: &str) -> Result<Seen, String> {
    let v: serde_json::Value =
        serde_json::from_str(line).map_err(|_| format!("the program printed `{line}`"))?;
    let text = |key: &str| v.get(key).and_then(|x| x.as_str()).map(str::to_string);
    let address = text("address")
        .and_then(|a| a.parse().ok())
        .ok_or_else(|| format!("the program printed no address in `{line}`"))?;
    let redfish = match text("redfish").as_deref() {
        Some("closed") => Redfish::Closed,
        Some("ok") => Redfish::Root {
            vendor: text("vendor").filter(|s| !s.trim().is_empty()),
            product: text("product").filter(|s| !s.trim().is_empty()),
            bluefield: v
                .get("bluefield")
                .and_then(|x| x.as_bool())
                .unwrap_or(false),
        },
        Some(why) => Redfish::NoRoot(why.trim_start_matches("error: ").to_string()),
        None => return Err(format!("the program printed no `redfish` in `{line}`")),
    };
    Ok(Seen {
        address,
        ssh: v.get("ssh").and_then(|x| x.as_bool()).unwrap_or(false),
        banner: text("banner").unwrap_or_default(),
        redfish,
    })
}

/// Looks at each address from `target` (this host): one answer per address, in their order.
fn look(
    runner: &Runner,
    target: &Target,
    (ssh_port, https_port): (u16, u16),
    addresses: &[IpAddr],
) -> Result<Vec<Seen>, String> {
    let runner = runner
        .clone()
        .with_timeout(runner.timeout().max(deadline(addresses.len())));
    let fixed = [
        ssh_port.to_string(),
        https_port.to_string(),
        AT_ONCE.to_string(),
    ];
    let listed: Vec<String> = addresses.iter().map(IpAddr::to_string).collect();
    let mut argv = vec!["python3", "-c", PROGRAM];
    argv.extend(fixed.iter().map(String::as_str));
    argv.extend(listed.iter().map(String::as_str));
    let out = match runner.run(target, &argv, None) {
        Err(RunError::NotFound { .. }) => {
            return Err("`python3` is not installed on this host".to_string());
        }
        other => other.map_err(|e| e.to_string())?,
    };
    if out.status == 127 {
        return Err("`python3` is not installed on this host".to_string());
    }
    let text = out.stdout_text();
    let seen: Vec<Seen> = text
        .lines()
        .filter(|l| l.trim_start().starts_with('{'))
        .map(parse_line)
        .collect::<Result<_, _>>()?;
    for address in addresses {
        if !seen.iter().any(|s| s.address == *address) {
            return Err(format!(
                "the program printed nothing for {address} ({})",
                out.stderr_text()
                    .lines()
                    .rev()
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                    .unwrap_or("it printed no message")
            ));
        }
    }
    Ok(seen)
}

/// An address the site definition states, with whose it is.
struct Stated<'a> {
    controller: &'a SiteController,
    role: Role,
    address: IpAddr,
}

fn stated(sd: &SiteDef) -> Vec<Stated<'_>> {
    let mut out = Vec::new();
    for sc in &sd.hosts.site_controllers {
        out.push(Stated {
            controller: sc,
            role: Role::HostBmc,
            address: sc.bmc,
        });
        if let Some(address) = sc.dpu_bmc {
            out.push(Stated {
                controller: sc,
                role: Role::DpuBmc,
                address,
            });
        }
        if let Some(ssh) = &sc.dpu_ssh {
            out.push(Stated {
                controller: sc,
                role: Role::DpuOs,
                address: ssh.address,
            });
        }
    }
    out
}

/// The host addresses of a prefix that is swept: IPv4, and no larger than a /24.
fn swept(prefix: &IpNet) -> Option<Vec<IpAddr>> {
    let IpNet::V4(v4) = prefix else {
        return None;
    };
    let hosts: Vec<IpAddr> = v4.hosts().map(IpAddr::V4).collect();
    (hosts.len() <= MOST_ADDRESSES).then_some(hosts)
}

/// A finding: whether it blocks, what was seen, and what to do. One finding has no semicolon:
/// the report splits a result there.
struct Finding {
    blocks: bool,
    observed: String,
    fix: &'static str,
}

/// The check: `local` is this host in production, a stand-in `ssh` in the tests.
fn check(sd: &SiteDef, runner: &Runner, local: &Target) -> eyre::Result<Outcome> {
    let segments: &[Segment] = &sd.network.segments.control_plane_oob;
    let stated = stated(sd);
    let segment_of = |address: IpAddr| segments.iter().find(|s| s.prefix.contains(&address));
    // Every address of each prefix that is swept, then each stated address not among them.
    let mut addresses: Vec<IpAddr> = Vec::new();
    let mut findings: Vec<Finding> = Vec::new();
    for s in segments {
        match swept(&s.prefix) {
            Some(hosts) => addresses.extend(hosts),
            None => findings.push(Finding {
                blocks: false,
                observed: format!(
                    "{} is not IPv4 or is larger than a /24, and was not swept",
                    s.prefix
                ),
                fix: FIX_PREFIX,
            }),
        }
    }
    let in_sweep = addresses.len();
    for st in &stated {
        if !addresses.contains(&st.address) {
            addresses.push(st.address);
        }
    }
    let seen = look(runner, local, (SSH_PORT, HTTPS_PORT), &addresses).map_err(|e| {
        eyre!("could not look at the control-plane OOB addresses from this host: {e}")
    })?;
    // What each address is by what it answers. An address that cannot be told is an error for
    // the whole check: a verdict that left it out would call a prefix clean that holds an
    // unknown device.
    let mut kinds: Vec<(IpAddr, Option<Kind>)> = Vec::new();
    let mut untold: Vec<String> = Vec::new();
    for s in &seen {
        match classify(s) {
            Ok(kind) => kinds.push((s.address, kind)),
            Err(why) => untold.push(why),
        }
    }
    if !untold.is_empty() {
        return Err(eyre!(
            "could not tell what answers at {}",
            untold.join("; ")
        ));
    }
    // Each stated `dpuSsh` where SSH answers with no Redfish is logged in to: a DPU there names
    // the gateway of its prefix, and is itself confirmed as a DPU's OS.
    let mut logins: Vec<(IpAddr, Result<DpuSays, String>)> = Vec::new();
    let mut gateways: Vec<(IpNet, IpAddr, &str)> = Vec::new();
    let mut unnamed: Vec<(IpNet, String)> = Vec::new();
    for st in stated.iter().filter(|st| st.role == Role::DpuOs) {
        let ssh_only = kinds
            .iter()
            .any(|(a, k)| *a == st.address && *k == Some(Kind::SshOnly));
        let Some(target) = frr::ssh_target(st.controller).filter(|_| ssh_only) else {
            continue;
        };
        let says = ask_dpu(runner, &target);
        if let (Ok(says), Some(segment)) = (&says, segment_of(st.address))
            && says.is_dpu
        {
            match says.next_hop.filter(|hop| segment.prefix.contains(hop)) {
                Some(hop) => {
                    if !gateways
                        .iter()
                        .any(|(p, g, _)| *p == segment.prefix && *g == hop)
                    {
                        gateways.push((segment.prefix, hop, st.controller.host_name.as_str()));
                    }
                }
                // A DPU that answered and named no gateway inside its prefix: what it printed is
                // kept for the result.
                None => unnamed.push((segment.prefix, says.route.clone())),
            }
        }
        logins.push((st.address, says));
    }
    let found_in = |prefix: IpNet| gateways.iter().any(|(p, _, _)| *p == prefix);
    let dpus_stated_in = |prefix: IpNet| {
        stated
            .iter()
            .any(|st| st.role == Role::DpuOs && prefix.contains(&st.address))
    };
    // An SSH-only address is now told: the gateway a DPU named; a DPU that said so itself; a
    // machine that accepts the login and is no DPU; an SSH server that is not the gateway,
    // where the gateway is known and is another address; the stated gateway in a prefix that states no DPU, where nothing else
    // looks like it. Otherwise it stays one or the other.
    for (address, kind) in &mut kinds {
        if *kind != Some(Kind::SshOnly) {
            continue;
        }
        let segment = segment_of(*address);
        let login = logins.iter().find(|(a, _)| a == address).map(|(_, l)| l);
        *kind = Some(if gateways.iter().any(|(_, g, _)| g == address) {
            Kind::Gateway
        } else if let Some(Ok(says)) = login {
            if says.is_dpu {
                Kind::DpuOs
            } else {
                Kind::Unknown("a machine that accepts the DPU's login and is not a DPU".to_string())
            }
        } else if segment.is_some_and(|s| found_in(s.prefix)) {
            Kind::SshNotGateway
        } else if segment.is_some_and(|s| s.gateway == *address && !dpus_stated_in(s.prefix)) {
            Kind::Gateway
        } else {
            Kind::SshOnly
        });
    }
    let kind_of = |address: IpAddr| -> Option<&Kind> {
        kinds
            .iter()
            .find(|(a, _)| *a == address)
            .and_then(|(_, k)| k.as_ref())
    };
    // The stated gateway of each prefix against the one a DPU named.
    for s in segments {
        let named: Vec<&(IpNet, IpAddr, &str)> =
            gateways.iter().filter(|(p, _, _)| *p == s.prefix).collect();
        if !named.is_empty() && !named.iter().any(|(_, g, _)| *g == s.gateway) {
            findings.push(Finding {
                blocks: true,
                observed: format!(
                    "the gateway of {} is stated as {}, and {} this host through {}",
                    s.prefix,
                    s.gateway,
                    named
                        .iter()
                        .map(|(_, _, sc)| format!("the DPU of {sc}"))
                        .collect::<Vec<_>>()
                        .join(" and ")
                        + if named.len() == 1 {
                            " reaches"
                        } else {
                            " reach"
                        },
                    named
                        .iter()
                        .map(|(_, g, _)| g.to_string())
                        .collect::<Vec<_>>()
                        .join(" and ")
                ),
                fix: FIX_GATEWAY,
            });
        }
    }
    let is_stated = |address: IpAddr| stated.iter().any(|st| st.address == address);
    // Addresses that answer in a swept prefix and are stated for nothing, the gateway aside.
    let unstated: Vec<(IpAddr, &Kind)> = addresses[..in_sweep]
        .iter()
        .filter(|a| !is_stated(**a))
        .filter_map(|a| kind_of(*a).map(|k| (*a, k)))
        .filter(|(_, k)| **k != Kind::Gateway)
        .collect();
    let mut named: Vec<IpAddr> = Vec::new();
    let mut held: Vec<String> = Vec::new();
    for sc in &sd.hosts.site_controllers {
        let mut parts = Vec::new();
        for st in stated.iter().filter(|st| std::ptr::eq(st.controller, sc)) {
            let what = format!("`{}` of {}", st.role.key(), sc.host_name);
            // The same kind of device, answering in the same prefix at an address stated for
            // nothing: where a device that moved would be.
            let elsewhere: Vec<IpAddr> = unstated
                .iter()
                .filter(|(a, k)| {
                    st.role.is(k)
                        && segment_of(*a).map(|s| s.prefix)
                            == segment_of(st.address).map(|s| s.prefix)
                })
                .map(|(a, _)| *a)
                .collect();
            let moved = if elsewhere.is_empty() {
                String::new()
            } else {
                // An address stated for nothing was not logged in to: for a DPU's OS it is
                // named by what answers there, not as a DPU.
                let one = elsewhere.len() == 1;
                let answers = match st.role {
                    Role::DpuOs if one => "an SSH server with no Redfish answers".to_string(),
                    Role::DpuOs => "more than one SSH server with no Redfish answers".to_string(),
                    _ => format!(
                        "{} answers as {}",
                        if one { "one" } else { "more than one" },
                        st.role.device()
                    ),
                };
                format!(
                    ", and {answers} at {}, stated for nothing",
                    elsewhere
                        .iter()
                        .map(IpAddr::to_string)
                        .collect::<Vec<_>>()
                        .join(" and ")
                )
            };
            match kind_of(st.address) {
                Some(kind) if st.role.is(kind) => {
                    parts.push(format!("{} {}", st.role.key(), st.address));
                    if segment_of(st.address).is_none() {
                        findings.push(Finding {
                            blocks: false,
                            observed: format!(
                                "{what} ({}) lies in no `controlPlaneOob` prefix, so nothing \
                                 around it was looked at",
                                st.address
                            ),
                            fix: FIX_PREFIX,
                        });
                    }
                }
                // SSH answers there, the login did not confirm a DPU, and no other DPU of the
                // prefix named the gateway: it cannot be said that this is not the gateway.
                Some(Kind::SshOnly) => {
                    let why = logins
                        .iter()
                        .find(|(a, _)| *a == st.address)
                        .and_then(|(_, l)| l.as_ref().err())
                        .map(|e| format!(" ({e})"))
                        .unwrap_or_default();
                    findings.push(Finding {
                        blocks: false,
                        observed: format!(
                            "{what} is {}, where an SSH server answers that could not be \
                             confirmed as the DPU's OS{why}, and the gateway of its prefix is \
                             not known",
                            st.address
                        ),
                        fix: FIX_UNTOLD,
                    });
                }
                Some(kind) => {
                    named.extend(&elsewhere);
                    // What was seen, and no more: SSH with no Redfish was not logged in to.
                    let there = match kind {
                        Kind::SshNotGateway => "Redfish does not answer and SSH does".to_string(),
                        kind => format!("{} answers", kind.text()),
                    };
                    findings.push(Finding {
                        blocks: true,
                        observed: format!("{what} is {}, where {there}{moved}", st.address),
                        fix: FIX_STATED,
                    });
                }
                None => {
                    named.extend(&elsewhere);
                    findings.push(Finding {
                        blocks: true,
                        observed: format!(
                            "{what} is {}, where nothing answers on SSH or Redfish{moved}",
                            st.address
                        ),
                        fix: if moved.is_empty() {
                            FIX_SILENT
                        } else {
                            FIX_STATED
                        },
                    });
                }
            }
        }
        if !parts.is_empty() {
            held.push(format!("{} ({})", sc.host_name, parts.join(", ")));
        }
    }
    for (address, kind) in &unstated {
        if named.contains(address) {
            continue;
        }
        if **kind == Kind::SshOnly {
            let as_gateway = if segment_of(*address).is_some_and(|s| s.gateway == *address) {
                ", and the site definition states it as the gateway"
            } else {
                ""
            };
            // Why the gateway is not known: no DPU of the prefix was logged in to, or one was
            // and its route back names no gateway there.
            let why = match segment_of(*address)
                .and_then(|s| unnamed.iter().find(|(p, _)| *p == s.prefix))
            {
                Some((_, route)) => format!(
                    "a DPU in it was asked, and its route back to this host names no gateway \
                     inside the prefix (`{route}`)"
                ),
                None => "no DPU in it could be logged in to".to_string(),
            };
            findings.push(Finding {
                blocks: false,
                observed: format!(
                    "{address} answers on SSH with no Redfish and is a DPU's OS or the gateway: \
                     the gateway of its prefix could not be found, since {why}{as_gateway}"
                ),
                fix: FIX_UNTOLD,
            });
            continue;
        }
        let banner = seen
            .iter()
            .find(|s| s.address == *address)
            .map(|s| s.banner.as_str())
            .filter(|b| !b.is_empty())
            .map(|b| format!(" (its SSH server: {b})"))
            .unwrap_or_default();
        let answers = match kind {
            Kind::SshNotGateway => "answers on SSH with no Redfish".to_string(),
            kind => format!("answers as {}", kind.text()),
        };
        findings.push(Finding {
            blocks: false,
            observed: format!("{address} {answers}{banner} and is stated for no site controller"),
            fix: FIX_UNSTATED,
        });
    }
    let answering = kinds.iter().filter(|(_, k)| k.is_some()).count();
    if findings.is_empty() {
        let gateways_text: Vec<String> = segments
            .iter()
            .map(|s| {
                if found_in(s.prefix) {
                    format!("gateway {} as a DPU names it", s.gateway)
                } else {
                    format!("gateway of {} not verified (no DPU to ask)", s.prefix)
                }
            })
            .collect();
        return Ok(Outcome::Pass(format!(
            "{} addresses looked at in {} control-plane OOB prefix{}, {answering} answer, each \
             as stated: {}; {}",
            addresses.len(),
            segments.len(),
            if segments.len() == 1 { "" } else { "es" },
            held.join(", "),
            gateways_text.join(", ")
        )));
    }
    findings.sort_by_key(|f| !f.blocks);
    let blocks = findings.iter().any(|f| f.blocks);
    let observed = findings
        .iter()
        .map(|f| f.observed.as_str())
        .collect::<Vec<_>>()
        .join("; ");
    let mut fixes: Vec<&str> = Vec::new();
    for f in &findings {
        if !fixes.contains(&f.fix) {
            fixes.push(f.fix);
        }
    }
    let fix = fixes.join("; ");
    Ok(if blocks {
        Outcome::Fail { observed, fix }
    } else {
        Outcome::Warn { observed, fix }
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::fixture::Example;

    /// One line of the program for `address`, as the device `what` would answer.
    fn line(address: &str, what: &str) -> String {
        let root = |vendor: serde_json::Value, product: serde_json::Value, bluefield: bool| {
            json!({"address": address, "ssh": true, "banner": "SSH-2.0-OpenSSH_8.9",
                   "redfish": "ok", "vendor": vendor, "product": product, "bluefield": bluefield})
        };
        match what {
            "host" => root(
                json!("Dell"),
                json!("Integrated Dell Remote Access Controller"),
                false,
            ),
            "dpu-bmc" => root(json!("Nvidia"), json!("BlueField-3 DPU"), true),
            "no-vendor" => root(json!(null), json!(null), false),
            "ssh" => json!({"address": address, "ssh": true,
                            "banner": "SSH-2.0-OpenSSH_8.9p1 Ubuntu-3", "redfish": "closed"}),
            _ => json!({"address": address, "ssh": false, "banner": "", "redfish": "closed"}),
        }
        .to_string()
    }

    /// What the program prints for the prefix of the example, 10.10.248.48/28, when every
    /// device is where the example states it and the gateway answers on SSH; `changed` replaces
    /// the answer of the addresses it names, and adds those outside the prefix.
    fn answers(changed: &[(&str, &str)]) -> String {
        let mut lines: Vec<String> = (49..=62)
            .map(|n| {
                let address = format!("10.10.248.{n}");
                let what = changed.iter().find(|(a, _)| *a == address).map_or(
                    match n {
                        49..=51 => "host",
                        52..=54 => "dpu-bmc",
                        55..=57 | 62 => "ssh",
                        _ => "silent",
                    },
                    |(_, w)| w,
                );
                line(&address, what)
            })
            .collect();
        lines.extend(
            changed
                .iter()
                .filter(|(a, _)| !a.starts_with("10.10.248."))
                .map(|(a, w)| line(a, w)),
        );
        lines.join("\n")
    }

    /// What a DPU prints for a route back to this host through `gateway`.
    fn through(gateway: &str) -> String {
        format!("10.9.9.9 via {gateway} dev oob_net0 table 1001 src 10.10.248.55 uid 1000")
    }

    /// A stand-in `ssh`. The run of the program (from "this host") prints `out`. A login at a
    /// DPU's address in `refuse` ends as `ssh` does when the connection is cut; at any other the
    /// machine says it is a DPU, and prints `route` for the lookup through its interface and
    /// `vrf_route` for the one in its VRF.
    fn host_with(
        dir: &std::path::Path,
        out: &str,
        (route, vrf_route): (&str, &str),
        refuse: &[&str],
    ) -> Runner {
        let path = dir.join("ssh");
        let refused: String = refuse
            .iter()
            .map(|a| {
                format!(
                    "*@{a}*) echo 'kex_exchange_identification: Connection closed by remote \
                     host' >&2; exit 255 ;;\n"
                )
            })
            .collect();
        probe::write_script(
            &path,
            &format!(
                "case \"$*\" in\n\
                 *python3*) cat <<'NICO_EOF'\n{out}\nNICO_EOF\n;;\n\
                 {refused}\
                 *) echo '@@nico-pre:dpu@@'; echo yes\n\
                 echo '@@nico-pre:route@@'; echo '{route}'\n\
                 echo '@@nico-pre:vrfroute@@'; echo '{vrf_route}' ;;\n\
                 esac\n\
                 printf '\\n@nico-pre-exit=0@\\n' >&2"
            ),
        );
        Runner::default().with_ssh_program(path)
    }

    fn this_host() -> Target {
        Target::Ssh("stage".to_string())
    }

    fn seen(ssh: bool, redfish: Redfish) -> Seen {
        Seen {
            address: "10.10.248.60".parse().unwrap(),
            ssh,
            banner: String::new(),
            redfish,
        }
    }

    fn root(vendor: Option<&str>, product: Option<&str>, bluefield: bool) -> Redfish {
        Redfish::Root {
            vendor: vendor.map(str::to_string),
            product: product.map(str::to_string),
            bluefield,
        }
    }

    /// The rule that says what an address is, case by case.
    #[test]
    fn an_address_is_told_by_its_service_root() {
        let kind = |s: Seen| classify(&s).unwrap();
        assert_eq!(kind(seen(false, Redfish::Closed)), None);
        // SSH with no Redfish is a DPU's OS or the gateway: not told here.
        assert_eq!(kind(seen(true, Redfish::Closed)), Some(Kind::SshOnly));
        assert_eq!(
            kind(seen(true, root(Some("Lenovo"), Some("ThinkSystem"), false))),
            Some(Kind::HostBmc("Lenovo".to_string()))
        );
        // A host BMC that mentions a BlueField card it holds is still a host BMC.
        assert_eq!(
            kind(seen(true, root(Some("Dell"), None, true))),
            Some(Kind::HostBmc("Dell".to_string()))
        );
        for (product, bluefield) in [
            (Some("BlueField-3 DPU"), true),
            (Some("BlueField-3 DPU"), false),
            (None, true),
        ] {
            assert_eq!(
                kind(seen(true, root(Some("NVIDIA"), product, bluefield))),
                Some(Kind::DpuBmc),
                "{product:?} {bluefield}"
            );
        }
        // Nvidia, with a product that is not a BlueField, or with none and no mention of one.
        for (product, bluefield) in [(Some("DGX H100"), true), (None, false)] {
            let got = kind(seen(false, root(Some("Nvidia"), product, bluefield)));
            assert!(
                matches!(&got, Some(Kind::Unknown(what)) if what.contains("does not name BlueField")),
                "{got:?}"
            );
        }
        let got = kind(seen(false, Redfish::NoRoot("HTTP 404".to_string())));
        assert!(
            matches!(&got, Some(Kind::Unknown(what)) if what.contains("no Redfish service root (HTTP 404)")),
            "{got:?}"
        );
        // No maker in the service root: it cannot be told, and that is said.
        let err = classify(&seen(true, root(None, Some("BlueField-3 DPU"), true))).unwrap_err();
        assert_eq!(
            err,
            "10.10.248.60: its Redfish service root (`/redfish/v1`) has no `Vendor`"
        );
    }

    /// The real program, run on this host against two ports on localhost: an SSH server's
    /// first line is read, a closed HTTPS port is closed, and an HTTPS port that answers
    /// without TLS is something with no service root. The read of a real service root needs a
    /// TLS server and is not run here.
    #[test]
    fn the_program_looks_for_real() {
        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_err()
        {
            eprintln!("python3 is not installed here: the program was not run");
            return;
        }
        use std::io::Write as _;
        let here: IpAddr = "127.0.0.1".parse().unwrap();
        let serve = |greeting: &'static [u8]| {
            let listener = std::net::TcpListener::bind((here, 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            std::thread::spawn(move || {
                for mut stream in listener.incoming().take(4).flatten() {
                    stream.write_all(greeting).ok();
                }
            });
            port
        };
        let ssh = serve(b"SSH-2.0-stand-in\r\n");
        let closed = {
            let listener = std::net::TcpListener::bind((here, 0)).unwrap();
            listener.local_addr().unwrap().port()
        };
        let got = look(&Runner::default(), &Target::Local, (ssh, closed), &[here]).unwrap();
        assert_eq!(
            got,
            [Seen {
                address: here,
                ssh: true,
                banner: "SSH-2.0-stand-in".to_string(),
                redfish: Redfish::Closed,
            }]
        );
        let plain = serve(b"not tls\r\n");
        let got = look(&Runner::default(), &Target::Local, (closed, plain), &[here]).unwrap();
        assert!(!got[0].ssh, "{got:?}");
        assert!(matches!(got[0].redfish, Redfish::NoRoot(_)), "{got:?}");
    }

    /// The next hop is read from each form `ip route get` prints, and a route without one
    /// (the client is on the link) has none.
    #[test]
    fn the_next_hop_of_a_route_is_read() {
        let hop = |text: &str| next_hop(text).map(|a| a.to_string());
        assert_eq!(
            hop("10.9.9.9 via 10.10.248.62 dev oob_net0 src 10.10.248.55 uid 1000\n    cache"),
            Some("10.10.248.62".to_string())
        );
        assert_eq!(
            hop("10.9.9.9 via inet6 fe80::1 dev p0 src 10.10.248.55"),
            Some("fe80::1".to_string())
        );
        assert_eq!(hop("10.10.248.50 dev oob_net0 src 10.10.248.55"), None);
        assert_eq!(hop("RTNETLINK answers: Network is unreachable"), None);
    }

    /// The check with the gateway of the example, 10.10.248.62, named by every DPU.
    fn outcome(example: &Example, out: &str) -> eyre::Result<Outcome> {
        outcome_with(example, out, (&through("10.10.248.62"), ""), &[])
    }

    fn outcome_with(
        example: &Example,
        out: &str,
        routes: (&str, &str),
        refuse: &[&str],
    ) -> eyre::Result<Outcome> {
        let mut got = None;
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            got = Some(check(
                ctx.sd,
                &host_with(dir.path(), out, routes, refuse),
                &this_host(),
            ));
        });
        got.unwrap()
    }

    /// Every device where the example states it passes, naming them. The gateway answers on
    /// SSH with no Redfish, as a DPU's OS does: it is the gateway because the DPUs name it.
    #[test]
    fn devices_where_they_are_stated_pass() {
        let Outcome::Pass(text) = outcome(&Example::new(), &answers(&[])).unwrap() else {
            panic!("not a pass")
        };
        assert_eq!(
            text,
            "14 addresses looked at in 1 control-plane OOB prefix, 10 answer, each as stated: \
             sc1 (bmc 10.10.248.49, dpuBmc 10.10.248.52, dpuSsh 10.10.248.55), \
             sc2 (bmc 10.10.248.50, dpuBmc 10.10.248.53, dpuSsh 10.10.248.56), \
             sc3 (bmc 10.10.248.51, dpuBmc 10.10.248.54, dpuSsh 10.10.248.57); \
             gateway 10.10.248.62 as a DPU names it"
        );
    }

    /// The gateway is the one the DPUs name, not the one stated: a stated gateway that differs
    /// fails naming both, and what answers at the stated address is no longer taken for it.
    #[test]
    fn the_stated_gateway_is_verified_against_the_one_a_dpu_names() {
        let Outcome::Fail { observed, fix } = outcome_with(
            &Example::new(),
            &answers(&[("10.10.248.61", "ssh")]),
            (&through("10.10.248.61"), ""),
            &[],
        )
        .unwrap() else {
            panic!("not a failure")
        };
        let (first, second) = observed.split_once("; ").unwrap();
        assert_eq!(
            first,
            "the gateway of 10.10.248.48/28 is stated as 10.10.248.62, and the DPU of sc1 \
             reaches this host through 10.10.248.61"
        );
        assert!(
            second.starts_with("10.10.248.62 answers on SSH with no Redfish (its SSH server:")
                && second.ends_with("is stated for no site controller"),
            "{second}"
        );
        assert!(fix.starts_with("correct `gateway` of that prefix"), "{fix}");
    }

    /// A DPU keeps its OOB interface in a management VRF. Where the lookup through the interface
    /// finds nothing, the one in the VRF names the gateway. Where neither does, the DPUs are
    /// still DPUs, and the SSH-only address left over is not guessed: the result shows the
    /// route the DPU printed, and does not say that no DPU could be logged in to.
    #[test]
    fn the_gateway_is_looked_up_in_the_vrf_of_the_oob_interface() {
        let unreachable = "RTNETLINK answers: Network is unreachable";
        let Outcome::Pass(text) = outcome_with(
            &Example::new(),
            &answers(&[]),
            (unreachable, &through("10.10.248.62")),
            &[],
        )
        .unwrap() else {
            panic!("not a pass")
        };
        assert!(
            text.ends_with("gateway 10.10.248.62 as a DPU names it"),
            "{text}"
        );

        let Outcome::Warn { observed, .. } =
            outcome_with(&Example::new(), &answers(&[]), (unreachable, ""), &[]).unwrap()
        else {
            panic!("not a warning")
        };
        assert_eq!(
            observed,
            "10.10.248.62 answers on SSH with no Redfish and is a DPU's OS or the gateway: the \
             gateway of its prefix could not be found, since a DPU in it was asked, and its \
             route back to this host names no gateway inside the prefix (`RTNETLINK answers: \
             Network is unreachable`), and the site definition states it as the gateway"
        );
    }

    /// With no DPU of the prefix to log in to, the gateway is not known: an SSH server at a
    /// stated `dpuSsh` is not confirmed, and the one at the stated gateway is one or the other.
    /// Both are warnings that say so; nothing is guessed.
    #[test]
    fn without_a_dpu_to_ask_ssh_only_addresses_are_not_guessed() {
        let all = ["10.10.248.55", "10.10.248.56", "10.10.248.57"];
        let Outcome::Warn { observed, fix } = outcome_with(
            &Example::new(),
            &answers(&[]),
            (&through("10.10.248.62"), ""),
            &all,
        )
        .unwrap() else {
            panic!("not a warning")
        };
        let parts: Vec<&str> = observed.split("; ").collect();
        assert_eq!(parts.len(), 4, "{observed}");
        assert!(
            parts[0].starts_with(
                "`dpuSsh` of sc1 is 10.10.248.55, where an SSH server answers that could not \
                 be confirmed as the DPU's OS (ssh to ubuntu@10.10.248.55 failed: \
                 kex_exchange_identification"
            ) && parts[0].ends_with("and the gateway of its prefix is not known"),
            "{}",
            parts[0]
        );
        assert_eq!(
            parts[3],
            "10.10.248.62 answers on SSH with no Redfish and is a DPU's OS or the gateway: the \
             gateway of its prefix could not be found, since no DPU in it could be logged in \
             to, and the site definition states it as the gateway"
        );
        assert!(fix.starts_with("make a DPU of that prefix answer"), "{fix}");

        // One DPU that can be asked is enough: it names the gateway, so the SSH servers at the
        // other stated `dpuSsh` addresses are not the gateway, and the stated addresses hold.
        let Outcome::Pass(text) = outcome_with(
            &Example::new(),
            &answers(&[]),
            (&through("10.10.248.62"), ""),
            &["10.10.248.55", "10.10.248.56"],
        )
        .unwrap() else {
            panic!("not a pass")
        };
        assert!(
            text.ends_with("gateway 10.10.248.62 as a DPU names it"),
            "{text}"
        );
    }

    /// A device that is not where it is stated fails, and the address it may have moved to is
    /// named; one that answers nowhere fails with the other fix; a stated address where
    /// another kind of device answers fails naming that kind.
    #[test]
    fn a_device_that_moved_is_found() {
        let example = Example::new();
        let Outcome::Fail { observed, fix } = outcome(
            &example,
            &answers(&[
                ("10.10.248.52", "silent"),
                ("10.10.248.58", "dpu-bmc"),
                ("10.10.248.55", "silent"),
                ("10.10.248.59", "ssh"),
            ]),
        )
        .unwrap() else {
            panic!("not a failure")
        };
        assert_eq!(
            observed,
            "`dpuBmc` of sc1 is 10.10.248.52, where nothing answers on SSH or Redfish, and one \
             answers as a DPU's BMC at 10.10.248.58, stated for nothing; \
             `dpuSsh` of sc1 is 10.10.248.55, where nothing answers on SSH or Redfish, and an \
             SSH server with no Redfish answers at 10.10.248.59, stated for nothing"
        );
        assert!(
            fix.starts_with("correct `bmc`, `dpuBmc` or `dpuSsh`"),
            "{fix}"
        );

        let Outcome::Fail { observed, fix } =
            outcome(&example, &answers(&[("10.10.248.56", "silent")])).unwrap()
        else {
            panic!("not a failure")
        };
        assert_eq!(
            observed,
            "`dpuSsh` of sc2 is 10.10.248.56, where nothing answers on SSH or Redfish"
        );
        assert!(fix.contains("`fabric.dpu.reach`"), "{fix}");

        let Outcome::Fail { observed, .. } =
            outcome(&example, &answers(&[("10.10.248.49", "dpu-bmc")])).unwrap()
        else {
            panic!("not a failure")
        };
        assert_eq!(
            observed,
            "`bmc` of sc1 is 10.10.248.49, where a DPU's BMC answers"
        );

        // SSH with no Redfish at a stated BMC address was not logged in to: only what was seen
        // is said, not what the machine is.
        let Outcome::Fail { observed, .. } =
            outcome(&example, &answers(&[("10.10.248.52", "ssh")])).unwrap()
        else {
            panic!("not a failure")
        };
        assert_eq!(
            observed,
            "`dpuBmc` of sc1 is 10.10.248.52, where Redfish does not answer and SSH does"
        );
    }

    /// A device nobody states, and a stated address outside every prefix, are warnings; an
    /// address that cannot be told is an error that names it.
    #[test]
    fn what_is_not_stated_is_reported() {
        let example = Example::new();
        let Outcome::Warn { observed, fix } =
            outcome(&example, &answers(&[("10.10.248.60", "ssh")])).unwrap()
        else {
            panic!("not a warning")
        };
        assert_eq!(
            observed,
            "10.10.248.60 answers on SSH with no Redfish (its SSH server: \
             SSH-2.0-OpenSSH_8.9p1 Ubuntu-3) and is stated for no site controller"
        );
        assert!(fix.starts_with("state the device"), "{fix}");

        let err = outcome(&example, &answers(&[("10.10.248.60", "no-vendor")]))
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "could not tell what answers at 10.10.248.60: its Redfish service root \
             (`/redfish/v1`) has no `Vendor`"
        );

        let outside = Example::new();
        outside.splice("site-def.yaml", "bmc: 10.10.248.51,", "bmc: 10.10.249.5,");
        let Outcome::Warn { observed, fix } = outcome(
            &outside,
            &answers(&[("10.10.248.51", "silent"), ("10.10.249.5", "host")]),
        )
        .unwrap() else {
            panic!("not a warning")
        };
        assert_eq!(
            observed,
            "`bmc` of sc3 (10.10.249.5) lies in no `controlPlaneOob` prefix, so nothing around \
             it was looked at"
        );
        assert!(fix.starts_with("add the prefix"), "{fix}");
    }

    /// A program that prints nothing for an address is an error, not a verdict.
    #[test]
    fn a_missing_answer_is_an_error() {
        let err = outcome(&Example::new(), &line("10.10.248.49", "host"))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("could not look at the control-plane OOB addresses from this host")
                && err.contains("printed nothing for 10.10.248.50"),
            "{err}"
        );
    }
}
