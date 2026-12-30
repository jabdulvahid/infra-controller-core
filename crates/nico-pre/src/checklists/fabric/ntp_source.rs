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

//! `fabric.dpu.ntp-source` and `fabric.cp.ntp-source`: each control-plane DPU, and each site
//! controller, has a time client that is synchronised to a server.
//!
//! A DPU has no clock that keeps time while it is off, so its time is whatever its time client
//! gets from the network. `fabric.clock.skew` says that a clock is wrong; this check says why,
//! and finds a DPU whose clock is right today and will not stay so.
//!
//! The DPU's OS is asked over `dpuSsh` which time service is active, and that service is asked
//! what it follows: `ntpq -pn` for ntpsec or ntpd (a BlueField image runs `ntpsec@mgmt`, ntpsec
//! in its management VRF), `chronyc -n sources` for chrony, `timedatectl timesync-status` for
//! systemd-timesyncd. The servers the client is configured with are read from its files, so a
//! client that reaches none of them is reported with their names. Any other time service is
//! named and not judged.
//!
//! `fabric.cp.ntp-source` asks each site controller the same over SSH to its `hostName`. A site
//! controller keeps time while it is off, so a wrong time source shows there later: as clocks
//! that drift apart.

use eyre::eyre;

use super::frr::{self, Sections};
use crate::harness::{Ctx, Outcome};
use crate::probe::{self, Runner, Target};
use crate::sitedef::SiteDef;

/// What a machine is asked: the active services whose names say time, what each client this check
/// knows says of its sources, the servers in their configuration files, and whether ntpsec was
/// given servers by DHCP.
pub(super) const SCRIPT: &str = r#"echo '@@nico-pre:units@@'
systemctl list-units --type=service --state=active --no-legend '*ntp*' 'chrony*' '*timesync*' 2>/dev/null | awk '{print $1}'
echo '@@nico-pre:ntpq@@'
ntpq -pn 2>&1
echo '@@nico-pre:chrony@@'
chronyc -n sources 2>&1
echo '@@nico-pre:timesyncd@@'
timedatectl timesync-status 2>&1
echo '@@nico-pre:servers@@'
grep -h -E '^[[:space:]]*(server|pool)[[:space:]]' /etc/ntpsec/ntp.conf /run/ntpsec/ntp.conf.dhcp /etc/ntp.conf /etc/chrony/chrony.conf /etc/chrony.conf /etc/chrony/conf.d/*.conf /etc/chrony/sources.d/*.sources /etc/chrony.d/*.conf 2>/dev/null
grep -h -E '^[[:space:]]*(NTP|FallbackNTP)=' /etc/systemd/timesyncd.conf /etc/systemd/timesyncd.conf.d/*.conf 2>/dev/null
echo '@@nico-pre:dhcp@@'
if [ -e /run/ntpsec/ntp.conf.dhcp ]; then echo yes; else echo no; fi
true
"#;

/// What differs between the two kinds of machine: what one is called, what to do about each
/// finding, and whether a client with no server is said to have none from DHCP.
struct Kind {
    noun: &'static str,
    fix_servers: &'static str,
    fix_client: &'static str,
    fix_unknown: &'static str,
    says_dhcp: bool,
}

const DPU: Kind = Kind {
    noun: "control-plane DPU",
    fix_servers: "give the DPU time servers it can reach from its OOB network: in the DHCP \
                  answer there, which the image's ntpsec takes them from, or in the client's \
                  configuration (`/etc/ntpsec/ntp.conf`, `/etc/chrony/chrony.conf`, \
                  `/etc/systemd/timesyncd.conf`)",
    fix_client: "start a time client on the DPU (a BlueField image has `ntpsec@mgmt`)",
    fix_unknown: "use ntpsec, chrony or systemd-timesyncd on the DPU, which this check reads, or \
                  confirm by hand that the service named is synchronised",
    says_dhcp: true,
};

const SITE_CONTROLLER: Kind = Kind {
    noun: "site controller",
    fix_servers: "give the site controller time servers it can reach, in its time client's \
                  configuration (`/etc/chrony/chrony.conf`, `/etc/systemd/timesyncd.conf`, \
                  `/etc/ntpsec/ntp.conf`)",
    fix_client: "start a time client on the site controller (chrony, systemd-timesyncd or \
                 ntpsec)",
    fix_unknown: "use chrony, systemd-timesyncd or ntpsec on the site controller, which this \
                  check reads, or confirm by hand that the service named is synchronised",
    says_dhcp: false,
};

pub(super) fn run(ctx: &Ctx) -> eyre::Result<Outcome> {
    let control_plane_dpu = !ctx.decided("dpu-in-the-site-controllers", "no DPU");
    check(ctx.sd, control_plane_dpu, &probe::shared())
}

/// `fabric.cp.ntp-source`.
pub(super) fn run_cp(ctx: &Ctx) -> eyre::Result<Outcome> {
    check_cp(ctx.sd, &probe::shared())
}

/// A time client this check can ask.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Client {
    /// ntpsec or ntpd: asked with `ntpq`.
    Ntp,
    Chrony,
    Timesyncd,
}

/// The client a service is, by its unit name: `ntpsec@mgmt.service` is ntpsec. The units that
/// only help a client (`ntpsec-systemd-netif`, `chrony-wait`) are none.
fn client_of(unit: &str) -> Option<Client> {
    let name = unit.trim_end_matches(".service");
    match name.split('@').next().unwrap_or(name) {
        "ntpsec" | "ntp" | "ntpd" => Some(Client::Ntp),
        "chrony" | "chronyd" => Some(Client::Chrony),
        "systemd-timesyncd" => Some(Client::Timesyncd),
        _ => None,
    }
}

/// Whether a unit only helps a time client, and is no time service of its own.
fn is_helper(unit: &str) -> bool {
    ["ntpsec-", "ntp-systemd-netif", "chrony-", "ntpdate"]
        .iter()
        .any(|helper| unit.starts_with(helper))
}

/// The server a client follows, as the client names it, or nothing when it follows none.
fn followed(client: Client, said: &str) -> Option<String> {
    // The sources of ntpq and chronyc are the lines under the rule of `=`: nothing above it,
    // and nothing a client that could not be asked printed, is taken for a source.
    let sources = || said.lines().skip_while(|l| !l.starts_with("====")).skip(1);
    match client {
        // `ntpq -pn`: the peer in use is the line that starts with `*` (`o` with a pulse).
        Client::Ntp => sources()
            .find(|l| l.starts_with('*') || l.starts_with('o'))
            .and_then(|l| {
                let mut words = l[1..].split_whitespace();
                let (remote, _refid, stratum) = (words.next()?, words.next()?, words.next()?);
                Some(format!("{remote}, stratum {stratum}"))
            }),
        // `chronyc -n sources`: the source in use is `^*` (`#*` for a reference clock).
        Client::Chrony => sources()
            .find(|l| l.starts_with("^*") || l.starts_with("#*"))
            .and_then(|l| {
                let mut words = l.split_whitespace().skip(1);
                let (name, stratum) = (words.next()?, words.next()?);
                Some(format!("{name}, stratum {stratum}"))
            }),
        // `timedatectl timesync-status`: `Server:` is an address once a server answered.
        Client::Timesyncd => {
            let field = |key: &str| {
                said.lines()
                    .find_map(|l| l.trim().strip_prefix(key))
                    .map(str::trim)
            };
            let server = field("Server:")?.split_whitespace().next()?;
            server.parse::<std::net::IpAddr>().ok()?;
            let stratum = field("Stratum:")?.parse::<u8>().ok()?;
            (1..=15)
                .contains(&stratum)
                .then(|| format!("{server}, stratum {stratum}"))
        }
    }
}

/// The servers in the lines of the clients' configuration files: the name after `server` or
/// `pool`, and each name of `NTP=` and `FallbackNTP=`.
fn configured(lines: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in lines.lines().map(str::trim) {
        let names: Vec<&str> = match line.split_once('=') {
            Some((key, value)) if key == "NTP" || key == "FallbackNTP" => {
                value.split_whitespace().collect()
            }
            _ => line.split_whitespace().skip(1).take(1).collect(),
        };
        for name in names {
            if !out.iter().any(|o| o == name) {
                out.push(name.to_string());
            }
        }
    }
    out
}

/// What one machine's time client is doing.
#[derive(Debug, PartialEq)]
pub(super) enum State {
    /// The service, and the server it follows.
    Synchronised(String, String),
    /// The service runs and follows no server: the servers it is configured with, whether
    /// ntpsec was given any by DHCP (said only for ntpsec), and what the client printed when it
    /// could not be asked.
    NotSynchronised {
        service: String,
        servers: Vec<String>,
        from_dhcp: Option<bool>,
        said: Option<String>,
    },
    /// No time service is active.
    NoClient,
    /// Time services run that this check does not read.
    NotUnderstood(Vec<String>),
}

impl State {
    /// The client and the server it follows, as the client names the server, when it follows
    /// one.
    pub(super) fn following(&self) -> Option<(&str, &str)> {
        match self {
            State::Synchronised(service, server) => {
                Some((service, server.split(',').next().unwrap_or(server)))
            }
            _ => None,
        }
    }
}

pub(super) fn read(text: &Sections) -> State {
    let section = |label: &str| text.get(label).unwrap_or_default();
    let units: Vec<&str> = section("units")
        .lines()
        .map(str::trim)
        .filter(|u| !u.is_empty() && !is_helper(u))
        .collect();
    let Some((unit, client)) = units.iter().find_map(|u| client_of(u).map(|c| (*u, c))) else {
        return if units.is_empty() {
            State::NoClient
        } else {
            State::NotUnderstood(units.iter().map(|u| u.to_string()).collect())
        };
    };
    let service = unit.trim_end_matches(".service").to_string();
    let said = section(match client {
        Client::Ntp => "ntpq",
        Client::Chrony => "chrony",
        Client::Timesyncd => "timesyncd",
    });
    if let Some(server) = followed(client, said) {
        return State::Synchronised(service, server);
    }
    // A client that lists no source at all could not be asked: its own words say why.
    let lists_sources = match client {
        Client::Ntp | Client::Chrony => said.lines().any(|l| l.starts_with("====")),
        Client::Timesyncd => said.contains("Server:") || said.contains("Poll interval:"),
    };
    State::NotSynchronised {
        service,
        servers: configured(section("servers")),
        from_dhcp: (client == Client::Ntp).then(|| section("dhcp").trim() == "yes"),
        said: (!lists_sources)
            .then(|| said.lines().map(str::trim).find(|l| !l.is_empty()))
            .flatten()
            .map(str::to_string),
    }
}

/// A finding about one machine: whether it blocks, what was seen, and what to do. One finding has
/// no semicolon: the report splits a result there.
struct Finding {
    blocks: bool,
    observed: String,
    fix: &'static str,
}

fn judge(label: &str, state: &State, kind: &Kind) -> Result<String, Finding> {
    match state {
        State::Synchronised(service, server) => Ok(format!("{label} ({service} to {server})")),
        State::NotSynchronised {
            service,
            servers,
            from_dhcp,
            said,
        } => {
            let listed = if servers.is_empty() {
                "it has no server configured".to_string()
            } else {
                format!("its servers: {}", servers.join(", "))
            };
            let dhcp = match from_dhcp {
                Some(false) if kind.says_dhcp => ", and DHCP gave it none",
                _ => "",
            };
            let asked = said
                .as_ref()
                .map(|s| format!(", and asked for its sources it said `{s}`"))
                .unwrap_or_default();
            Err(Finding {
                blocks: true,
                observed: format!(
                    "{label}: `{service}` runs and is synchronised to no server ({listed}){dhcp}{asked}"
                ),
                fix: kind.fix_servers,
            })
        }
        State::NoClient => Err(Finding {
            blocks: true,
            observed: format!(
                "{label}: no time client runs (ntpsec, chrony and systemd-timesyncd are not \
                 active)"
            ),
            fix: kind.fix_client,
        }),
        State::NotUnderstood(units) => Err(Finding {
            blocks: false,
            observed: format!(
                "{label}: a time service this check does not read runs ({}), and whether it is \
                 synchronised is not known",
                units.join(", ")
            ),
            fix: kind.fix_unknown,
        }),
    }
}

fn check(sd: &SiteDef, control_plane_dpu: bool, runner: &Runner) -> eyre::Result<Outcome> {
    if !control_plane_dpu {
        return Ok(Outcome::Skip(
            "no DPU: the site controllers have no control-plane DPU".to_string(),
        ));
    }
    let dpus = frr::dpus(sd);
    if dpus.read.is_empty() {
        return Ok(Outcome::Skip(format!(
            "no site controller states dpuSsh{}",
            frr::deferred_note(&dpus.deferred)
        )));
    }
    let machines: Vec<(String, Target)> = dpus
        .read
        .into_iter()
        .map(|d| (format!("the DPU of {}", d.controller.host_name), d.target))
        .collect();
    let note = frr::deferred_note(&dpus.deferred);
    report(&machines, &DPU, &note, runner)
}

fn check_cp(sd: &SiteDef, runner: &Runner) -> eyre::Result<Outcome> {
    let machines: Vec<(String, Target)> = sd
        .hosts
        .site_controllers
        .iter()
        .map(|sc| (sc.host_name.clone(), Target::Ssh(sc.host_name.clone())))
        .collect();
    report(&machines, &SITE_CONTROLLER, "", runner)
}

/// Asks each machine and gives the result of the check: a pass that names each client and its
/// server, the findings, or an error when no finding was made and a machine could not be read.
fn report(
    machines: &[(String, Target)],
    kind: &Kind,
    note: &str,
    runner: &Runner,
) -> eyre::Result<Outcome> {
    let (mut findings, mut unreached, mut held) = (Vec::new(), Vec::new(), Vec::new());
    for (label, target) in machines {
        match frr::read(runner, target, SCRIPT) {
            Err(e) => unreached.push(format!("{label}: {e}")),
            Ok(sections) => match judge(label, &read(&sections), kind) {
                Ok(text) => held.push(text),
                Err(finding) => findings.push(finding),
            },
        }
    }
    if findings.is_empty() {
        if !unreached.is_empty() {
            return Err(eyre!(
                "could not read the time client of {}",
                unreached.join("; ")
            ));
        }
        return Ok(Outcome::Pass(format!(
            "{} {}{} synchronised: {}{note}",
            held.len(),
            kind.noun,
            if held.len() == 1 { "" } else { "s" },
            held.join(", ")
        )));
    }
    findings.sort_by_key(|f| !f.blocks);
    let blocks = findings.iter().any(|f| f.blocks);
    let mut observed: Vec<String> = findings.iter().map(|f| f.observed.clone()).collect();
    // A machine that could not be asked is said beside the findings, not left out.
    observed.extend(
        unreached
            .iter()
            .map(|u| format!("could not read the time client of {u}")),
    );
    let mut fixes: Vec<&str> = Vec::new();
    for f in &findings {
        if !fixes.contains(&f.fix) {
            fixes.push(f.fix);
        }
    }
    let (observed, fix) = (format!("{}{note}", observed.join("; ")), fixes.join("; "));
    Ok(if blocks {
        Outcome::Fail { observed, fix }
    } else {
        Outcome::Warn { observed, fix }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::Example;

    /// `ntpq -pn` as ntpsec printed it on a BlueField DPU whose servers, the image's defaults,
    /// were out of reach.
    const NTPQ_NO_REACH: &str =
        "     remote           refid      st t when poll reach   delay   offset   jitter
===============================================================================
 0.ubuntu.pool.n .POOL.          16 p    -   64    0   0.0000   0.0000   0.0001
 1.ubuntu.pool.n .POOL.          16 p    -   64    0   0.0000   0.0000   0.0001
 2.ubuntu.pool.n .POOL.          16 p    -   64    0   0.0000   0.0000   0.0001
 3.ubuntu.pool.n .POOL.          16 p    -    8    0   0.0000   0.0000   0.0001";

    /// The same, of a client that follows a server.
    const NTPQ_SYNCHRONISED: &str =
        "     remote           refid      st t when poll reach   delay   offset   jitter
===============================================================================
*10.1.1.10       .GPS.            1 u   33   64  377   0.3120  -0.0210   0.0150
+10.1.1.11       10.1.1.10        2 u   12   64  377   0.4010   0.1020   0.0310";

    const CHRONY_SYNCHRONISED: &str =
        "MS Name/IP address         Stratum Poll Reach LastRx Last sample
===============================================================================
^* 10.1.1.10                     2   6   377    34   +12us[  +30us] +/-   15ms
^? 10.1.1.11                     0   6     0     -     +0ns[   +0ns] +/-    0ns";

    const TIMESYNCD_SYNCHRONISED: &str = "       Server: 10.1.1.10 (ntp.site1.example)
Poll interval: 34min 8s (min: 32s; max 34min 8s)
         Leap: normal
      Version: 4
      Stratum: 2";

    /// The image's default servers, as its ntpsec configuration lists them.
    const DEFAULT_SERVERS: &str = "pool 0.ubuntu.pool.ntp.org iburst
pool 1.ubuntu.pool.ntp.org iburst
server ntp.ubuntu.com";

    /// What a DPU prints for the script, by section.
    fn printed(units: &str, client: (&str, &str), servers: &str, dhcp: &str) -> String {
        let said = |label: &str| {
            if client.0 == label {
                client.1
            } else {
                "sh: not found"
            }
        };
        format!(
            "@@nico-pre:units@@\n{units}\n@@nico-pre:ntpq@@\n{}\n@@nico-pre:chrony@@\n{}\n\
             @@nico-pre:timesyncd@@\n{}\n@@nico-pre:servers@@\n{servers}\n@@nico-pre:dhcp@@\n{dhcp}\n",
            said("ntpq"),
            said("chrony"),
            said("timesyncd")
        )
    }

    fn state(units: &str, client: (&str, &str), servers: &str, dhcp: &str) -> State {
        read(&Sections::parse(&printed(units, client, servers, dhcp)))
    }

    /// Each client is read with its own command; a client that follows no server is reported
    /// with the servers it has; a helper unit is no client; an unknown service is named.
    #[test]
    fn each_client_is_asked_in_its_own_way() {
        assert_eq!(
            state("ntpsec@mgmt.service", ("ntpq", NTPQ_SYNCHRONISED), "", "no"),
            State::Synchronised(
                "ntpsec@mgmt".to_string(),
                "10.1.1.10, stratum 1".to_string()
            )
        );
        assert_eq!(
            state("chrony.service", ("chrony", CHRONY_SYNCHRONISED), "", "no"),
            State::Synchronised("chrony".to_string(), "10.1.1.10, stratum 2".to_string())
        );
        assert_eq!(
            state(
                "systemd-timesyncd.service",
                ("timesyncd", TIMESYNCD_SYNCHRONISED),
                "",
                "no"
            ),
            State::Synchronised(
                "systemd-timesyncd".to_string(),
                "10.1.1.10, stratum 2".to_string()
            )
        );
        // The DPU of the lab: ntpsec in the management VRF, the image's servers, none reached.
        assert_eq!(
            state(
                "ntpsec@mgmt.service",
                ("ntpq", NTPQ_NO_REACH),
                DEFAULT_SERVERS,
                "no"
            ),
            State::NotSynchronised {
                service: "ntpsec@mgmt".to_string(),
                servers: vec![
                    "0.ubuntu.pool.ntp.org".to_string(),
                    "1.ubuntu.pool.ntp.org".to_string(),
                    "ntp.ubuntu.com".to_string()
                ],
                from_dhcp: Some(false),
                said: None,
            }
        );
        // A client that cannot be asked says so in its own words.
        assert_eq!(
            state(
                "chronyd.service",
                ("chrony", "506 Cannot talk to daemon"),
                "",
                "no"
            ),
            State::NotSynchronised {
                service: "chronyd".to_string(),
                servers: Vec::new(),
                from_dhcp: None,
                said: Some("506 Cannot talk to daemon".to_string()),
            }
        );
        // timesyncd that has not heard from a server.
        assert!(matches!(
            state(
                "systemd-timesyncd.service",
                ("timesyncd", "       Server: n/a\nPoll interval: 0"),
                "NTP=10.1.1.10 10.1.1.11\nFallbackNTP=ntp.ubuntu.com",
                "no"
            ),
            State::NotSynchronised { servers, said: None, .. } if servers.len() == 3
        ));
        assert_eq!(
            state("ntpsec-systemd-netif.service", ("", ""), "", "no"),
            State::NoClient
        );
        assert_eq!(state("", ("", ""), "", "no"), State::NoClient);
        assert_eq!(
            state("openntpd.service", ("", ""), "", "no"),
            State::NotUnderstood(vec!["openntpd.service".to_string()])
        );
    }

    /// A stand-in `ssh`: a machine whose `ssh` arguments match a pattern of `by_pattern` prints
    /// what is given for it, and any other prints `otherwise`.
    fn stand_in(dir: &std::path::Path, by_pattern: &[(String, String)], otherwise: &str) -> Runner {
        let path = dir.join("ssh");
        let case = |pattern: &str, out: &str| {
            format!("{pattern}) cat <<'NICO_EOF'\n{out}\nNICO_EOF\n;;\n")
        };
        let cases: String = by_pattern
            .iter()
            .map(|(pattern, out)| case(pattern, out))
            .collect();
        probe::write_script(
            &path,
            &format!(
                "case \"$*\" in\n{cases}{}esac\nprintf '\\n@nico-pre-exit=0@\\n' >&2",
                case("*", otherwise)
            ),
        );
        Runner::default().with_ssh_program(path)
    }

    /// A stand-in `ssh`: each DPU prints what `by_address` gives for its address, and any other
    /// prints a synchronised ntpsec.
    fn site(dir: &std::path::Path, by_address: &[(&str, String)]) -> Runner {
        let by_pattern: Vec<(String, String)> = by_address
            .iter()
            .map(|(address, out)| (format!("*@{address}*"), out.clone()))
            .collect();
        let synchronised = printed(
            "ntpsec@mgmt.service",
            ("ntpq", NTPQ_SYNCHRONISED),
            "server 10.1.1.10",
            "yes",
        );
        stand_in(dir, &by_pattern, &synchronised)
    }

    /// A stand-in `ssh`: each site controller prints what `by_name` gives for its `hostName`,
    /// and any other prints a synchronised chrony.
    fn controllers(dir: &std::path::Path, by_name: &[(&str, String)]) -> Runner {
        let by_pattern: Vec<(String, String)> = by_name
            .iter()
            .map(|(name, out)| (format!("*\\ {name}\\ *"), out.clone()))
            .collect();
        let synchronised = printed(
            "chrony.service",
            ("chrony", CHRONY_SYNCHRONISED),
            "server 10.1.1.10",
            "no",
        );
        stand_in(dir, &by_pattern, &synchronised)
    }

    /// DPUs whose client follows a server pass, naming the client and the server; one whose
    /// client reaches none fails with its servers; one with no client fails; an unknown service
    /// alone is a warning.
    #[test]
    fn the_check_reads_every_dpu() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let Outcome::Pass(text) = check(ctx.sd, true, &site(dir.path(), &[])).unwrap() else {
                panic!("not a pass")
            };
            assert_eq!(
                text,
                "3 control-plane DPUs synchronised: the DPU of sc1 (ntpsec@mgmt to 10.1.1.10, \
                 stratum 1), the DPU of sc2 (ntpsec@mgmt to 10.1.1.10, stratum 1), the DPU of \
                 sc3 (ntpsec@mgmt to 10.1.1.10, stratum 1)"
            );

            let lab = printed(
                "ntpsec@mgmt.service",
                ("ntpq", NTPQ_NO_REACH),
                DEFAULT_SERVERS,
                "no",
            );
            let none = printed("", ("", ""), "", "no");
            let Outcome::Fail { observed, fix } = check(
                ctx.sd,
                true,
                &site(dir.path(), &[("10.10.248.56", lab), ("10.10.248.57", none)]),
            )
            .unwrap() else {
                panic!("not a failure")
            };
            assert_eq!(
                observed,
                "the DPU of sc2: `ntpsec@mgmt` runs and is synchronised to no server (its \
                 servers: 0.ubuntu.pool.ntp.org, 1.ubuntu.pool.ntp.org, ntp.ubuntu.com), and \
                 DHCP gave it none; the DPU of sc3: no time client runs (ntpsec, chrony and \
                 systemd-timesyncd are not active)"
            );
            assert!(
                fix.starts_with("give the DPU time servers it can reach")
                    && fix.contains("; start a time client"),
                "{fix}"
            );

            let other = printed("openntpd.service", ("", ""), "", "no");
            let Outcome::Warn { observed, fix } =
                check(ctx.sd, true, &site(dir.path(), &[("10.10.248.55", other)])).unwrap()
            else {
                panic!("not a warning")
            };
            assert_eq!(
                observed,
                "the DPU of sc1: a time service this check does not read runs \
                 (openntpd.service), and whether it is synchronised is not known"
            );
            assert!(
                fix.starts_with("use ntpsec, chrony or systemd-timesyncd"),
                "{fix}"
            );
        });
    }

    /// With no DPU the check does not apply; a DPU that prints nothing is an error alone, and
    /// is named beside a finding.
    #[test]
    fn what_cannot_be_read_is_said() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let outcome = check(ctx.sd, false, &site(dir.path(), &[])).unwrap();
            assert!(matches!(&outcome, Outcome::Skip(why) if why.starts_with("no DPU")));

            let silent = [("10.10.248.55", String::new())];
            let err = check(ctx.sd, true, &site(dir.path(), &silent))
                .unwrap_err()
                .to_string();
            assert!(
                err.starts_with("could not read the time client of the DPU of sc1: no output"),
                "{err}"
            );

            let both = [
                ("10.10.248.55", String::new()),
                ("10.10.248.56", printed("", ("", ""), "", "no")),
            ];
            let Outcome::Fail { observed, .. } =
                check(ctx.sd, true, &site(dir.path(), &both)).unwrap()
            else {
                panic!("not a failure")
            };
            let (first, second) = observed.split_once("; ").unwrap();
            assert!(
                first.starts_with("the DPU of sc2: no time client runs"),
                "{first}"
            );
            assert!(
                second.starts_with("could not read the time client of the DPU of sc1"),
                "{second}"
            );
        });
    }

    /// The site controllers are read the same way over their `hostName`: a pass names each
    /// client and its server; one whose client reaches no server fails with the site
    /// controller's fix and nothing said of DHCP; one that prints nothing is an error alone.
    #[test]
    fn the_check_reads_every_site_controller() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let Outcome::Pass(text) = check_cp(ctx.sd, &controllers(dir.path(), &[])).unwrap()
            else {
                panic!("not a pass")
            };
            assert_eq!(
                text,
                "3 site controllers synchronised: sc1 (chrony to 10.1.1.10, stratum 2), sc2 \
                 (chrony to 10.1.1.10, stratum 2), sc3 (chrony to 10.1.1.10, stratum 2)"
            );

            let no_reach = printed(
                "ntpsec.service",
                ("ntpq", NTPQ_NO_REACH),
                DEFAULT_SERVERS,
                "no",
            );
            let Outcome::Fail { observed, fix } =
                check_cp(ctx.sd, &controllers(dir.path(), &[("sc2", no_reach)])).unwrap()
            else {
                panic!("not a failure")
            };
            assert_eq!(
                observed,
                "sc2: `ntpsec` runs and is synchronised to no server (its servers: \
                 0.ubuntu.pool.ntp.org, 1.ubuntu.pool.ntp.org, ntp.ubuntu.com)"
            );
            assert!(
                fix.starts_with("give the site controller time servers it can reach"),
                "{fix}"
            );

            let silent = [("sc1", String::new())];
            let err = check_cp(ctx.sd, &controllers(dir.path(), &silent))
                .unwrap_err()
                .to_string();
            assert!(
                err.starts_with("could not read the time client of sc1: no output"),
                "{err}"
            );
        });
    }
}
