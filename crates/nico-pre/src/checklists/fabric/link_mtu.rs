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

//! `fabric.cp.mtu` and `fabric.dpu.mtu`: the MTU set on the interfaces of a site controller and
//! of its control-plane DPU.
//!
//! The MTU is set in more than one place. `network.siteControllerMtuSize` is the MTU of the
//! site controller's own interface toward its DPU: the control-plane DPU scripts write it into
//! the host's netplan, and nowhere else. `fabric.cp.mtu` reads it back from the host, on the
//! interface that carries the default route.
//!
//! The DPU's ports are not set from that value. HBN sets its uplinks and its host-facing port
//! to 9216 at startup, and the setting can be lost there when the ports are renamed. On a
//! managed DPU the NICo agent sets it again; a control-plane DPU has no agent. `fabric.dpu.mtu`
//! reads the ports in the DPU's OS and as HBN names them in its container.
//!
//! Neither check sends a packet: what the path carries is `fabric.mtu.path`.

use eyre::eyre;

use super::frr;
use crate::harness::{Ctx, Outcome};
use crate::probe::{self, Runner, Target};
use crate::sitedef::SiteDef;

/// The MTU HBN sets on its uplinks and its host-facing port, and the NICo agent restores on a
/// managed DPU.
const HBN_MTU: u32 = 9216;

/// What a site controller is asked: its default route (IPv4, else IPv6), then the interface
/// that route names and its MTU.
const HOST_SCRIPT: &str = r#"r=$( { ip -o -4 route show default; ip -o -6 route show default; } 2>/dev/null | head -n 1)
dev=$(printf '%s\n' "$r" | sed -n 's/.* dev \([^ ]*\).*/\1/p')
echo '@@nico-pre:link@@'
if [ -n "$dev" ]; then echo "$dev $(cat "/sys/class/net/$dev/mtu" 2>/dev/null)"; fi
true
"#;

/// What a DPU's OS is asked: the MTU of its uplinks and its host-facing port.
const DPU_SCRIPT: &str = r#"echo '@@nico-pre:os@@'
for i in p0 p1 pf0hpf; do echo "$i $(cat "/sys/class/net/$i/mtu" 2>/dev/null)"; done
true
"#;

/// The same ports as HBN names them, read inside its container.
const HBN_COMMAND: &str = r#"sh -c 'for i in p0_if p1_if pf0hpf_if; do echo "$i $(cat /sys/class/net/$i/mtu 2>/dev/null)"; done'"#;

const FIX_HOST: &str = "set the MTU of that interface in the site controller's netplan (the \
                        control-plane DPU scripts write `/etc/netplan/99_config.yaml` from \
                        `siteControllerMtuSize`), or correct `network.siteControllerMtuSize`";
const FIX_DPU: &str = "on the DPU, set the port's MTU to 9216 (`ip link set dev <port> mtu \
                       9216`, inside the HBN container for a port it names), as the NICo agent \
                       does on a managed DPU: HBN sets it at startup, where it can be lost when \
                       the ports are renamed";

/// `fabric.cp.mtu`.
pub(super) fn run_cp(ctx: &Ctx) -> eyre::Result<Outcome> {
    check_cp(ctx.sd, &probe::shared())
}

/// `fabric.dpu.mtu`.
pub(super) fn run_dpu(ctx: &Ctx) -> eyre::Result<Outcome> {
    let control_plane_dpu = !ctx.decided("dpu-in-the-site-controllers", "no DPU");
    check_dpu(ctx.sd, control_plane_dpu, &probe::shared())
}

/// The lines `name mtu` of a section, as they were printed: an interface that is not there
/// has no number.
fn links(text: &str) -> Vec<(String, Option<u32>)> {
    text.lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let name = words.next()?;
            Some((name.to_string(), words.next().and_then(|m| m.parse().ok())))
        })
        .collect()
}

fn check_cp(sd: &SiteDef, runner: &Runner) -> eyre::Result<Outcome> {
    let stated = sd.network.site_controller_mtu_size;
    let (mut findings, mut unread, mut held) = (Vec::new(), Vec::new(), Vec::new());
    for sc in &sd.hosts.site_controllers {
        let label = &sc.host_name;
        let sections = match frr::read(runner, &Target::Ssh(label.clone()), HOST_SCRIPT) {
            Ok(sections) => sections,
            Err(e) => {
                unread.push(format!("{label}: {e}"));
                continue;
            }
        };
        match links(sections.get("link").unwrap_or_default()).first() {
            None => unread.push(format!("{label}: it has no default route")),
            Some((name, None)) => unread.push(format!(
                "{label}: the MTU of `{name}`, which carries its default route, could not be \
                 read"
            )),
            Some((name, Some(mtu))) if *mtu == stated => held.push(format!("{label} ({name})")),
            Some((name, Some(mtu))) => findings.push(format!(
                "{label}: `{name}`, which carries its default route, has an MTU of {mtu}, and \
                 the site definition states {stated} (`network.siteControllerMtuSize`)"
            )),
        }
    }
    if findings.is_empty() {
        if !unread.is_empty() {
            return Err(eyre!(
                "could not read the interface of {}",
                unread.join("; ")
            ));
        }
        return Ok(Outcome::Pass(format!(
            "{} site controller{} the stated MTU of {stated} on the interface that carries \
             the default route: {}",
            held.len(),
            if held.len() == 1 { " has" } else { "s have" },
            held.join(", ")
        )));
    }
    let mut observed = findings;
    // A site controller that could not be read is said beside the findings, not left out.
    observed.extend(
        unread
            .iter()
            .map(|u| format!("could not read the interface of {u}")),
    );
    Ok(Outcome::Fail {
        observed: observed.join("; "),
        fix: FIX_HOST.to_string(),
    })
}

/// The ports of one DPU that are not at HBN's MTU, as `p0 (1500)`, and those with no number.
/// `inside` marks the ports read in the HBN container.
fn off(ports: &[(String, Option<u32>)], inside: bool) -> (Vec<String>, Vec<String>) {
    let name = |n: &str| {
        if inside {
            format!("{n} in HBN")
        } else {
            n.to_string()
        }
    };
    let (mut wrong, mut missing) = (Vec::new(), Vec::new());
    for (port, mtu) in ports {
        match mtu {
            Some(mtu) if *mtu == HBN_MTU => {}
            Some(mtu) => wrong.push(format!("{} ({mtu})", name(port))),
            None => missing.push(name(port)),
        }
    }
    (wrong, missing)
}

fn check_dpu(sd: &SiteDef, control_plane_dpu: bool, runner: &Runner) -> eyre::Result<Outcome> {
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
    let (mut findings, mut unread, mut held) = (Vec::new(), Vec::new(), Vec::new());
    for dpu in &dpus.read {
        let label = format!("the DPU of {}", dpu.controller.host_name);
        let os = frr::read(runner, &dpu.target, DPU_SCRIPT);
        let hbn = frr::read_hbn(runner, &dpu.target, &[("hbn", HBN_COMMAND)]);
        let (os, hbn) = match (os, hbn) {
            (Ok(os), Ok(hbn)) => (os, hbn),
            (Err(e), _) | (_, Err(e)) => {
                unread.push(format!("{label}: {e}"));
                continue;
            }
        };
        let (mut wrong, mut missing) = off(&links(os.get("os").unwrap_or_default()), false);
        let inside = off(&links(hbn.get("hbn").unwrap_or_default()), true);
        wrong.extend(inside.0);
        missing.extend(inside.1);
        if !missing.is_empty() {
            unread.push(format!("{label}: no MTU for {}", missing.join(", ")));
        }
        if !wrong.is_empty() {
            findings.push(format!(
                "{label}: an MTU that is not {HBN_MTU} on {}",
                wrong.join(", ")
            ));
        } else if missing.is_empty() {
            held.push(label);
        }
    }
    let note = frr::deferred_note(&dpus.deferred);
    if findings.is_empty() {
        if !unread.is_empty() {
            return Err(eyre!("could not read the ports of {}", unread.join("; ")));
        }
        return Ok(Outcome::Pass(format!(
            "{} control-plane DPU{}: the uplinks and the host-facing port at {HBN_MTU} in the OS \
             and in HBN: {}{note}",
            held.len(),
            if held.len() == 1 { "" } else { "s" },
            held.join(", ")
        )));
    }
    let mut observed = findings;
    // A DPU that could not be read is said beside the findings, not left out.
    observed.extend(
        unread
            .iter()
            .map(|u| format!("could not read the ports of {u}")),
    );
    Ok(Outcome::Fail {
        observed: format!("{}{note}", observed.join("; ")),
        fix: FIX_DPU.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::Example;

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

    /// What a site controller prints: the interface of its default route and its MTU.
    fn host(link: &str) -> String {
        format!("@@nico-pre:link@@\n{link}\n")
    }

    /// Site controllers by `hostName`; any other has `eth0` at the example's stated 9000.
    fn controllers(dir: &std::path::Path, by_name: &[(&str, String)]) -> Runner {
        let by_pattern: Vec<(String, String)> = by_name
            .iter()
            .map(|(name, out)| (format!("*\\ {name}\\ *"), out.clone()))
            .collect();
        stand_in(dir, &by_pattern, &host("eth0 9000"))
    }

    /// The interface of the default route with the stated MTU passes, naming it; another MTU
    /// fails with both values; a controller with no default route, or that prints nothing, is
    /// an error alone and is named beside a finding.
    #[test]
    fn a_site_controller_has_the_stated_mtu() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let Outcome::Pass(text) = check_cp(ctx.sd, &controllers(dir.path(), &[])).unwrap()
            else {
                panic!("not a pass")
            };
            assert_eq!(
                text,
                "3 site controllers have the stated MTU of 9000 on the interface that carries \
                 the default route: sc1 (eth0), sc2 (eth0), sc3 (eth0)"
            );

            let changed = [("sc2", host("ens1np0 1500")), ("sc3", host(""))];
            let Outcome::Fail { observed, fix } =
                check_cp(ctx.sd, &controllers(dir.path(), &changed)).unwrap()
            else {
                panic!("not a failure")
            };
            assert_eq!(
                observed,
                "sc2: `ens1np0`, which carries its default route, has an MTU of 1500, and the \
                 site definition states 9000 (`network.siteControllerMtuSize`); could not read \
                 the interface of sc3: it has no default route"
            );
            assert!(fix.starts_with("set the MTU of that interface"), "{fix}");

            let err = check_cp(ctx.sd, &controllers(dir.path(), &[("sc1", String::new())]))
                .unwrap_err()
                .to_string();
            assert!(
                err.starts_with("could not read the interface of sc1: no output"),
                "{err}"
            );
        });
    }

    /// What a DPU prints for both reads: its ports in the OS and as HBN names them.
    fn dpu(os: [&str; 3], hbn: [&str; 3]) -> String {
        format!(
            "@@nico-pre:os@@\np0 {}\np1 {}\npf0hpf {}\n@@nico-pre:hbn@@\np0_if {}\np1_if \
             {}\npf0hpf_if {}\n",
            os[0], os[1], os[2], hbn[0], hbn[1], hbn[2]
        )
    }

    /// DPUs by `dpuSsh` address; any other has every port at 9216.
    fn dpus(dir: &std::path::Path, by_address: &[(&str, String)]) -> Runner {
        let by_pattern: Vec<(String, String)> = by_address
            .iter()
            .map(|(address, out)| (format!("*@{address}*"), out.clone()))
            .collect();
        stand_in(dir, &by_pattern, &dpu(["9216"; 3], ["9216"; 3]))
    }

    /// Ports at 9216 in the OS and in HBN pass; a port at another MTU fails, named with its
    /// value and where it was read; a port with no number is an error alone and is named
    /// beside a finding; with no DPU the check does not apply.
    #[test]
    fn a_control_plane_dpu_keeps_the_mtu_hbn_sets() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let Outcome::Pass(text) = check_dpu(ctx.sd, true, &dpus(dir.path(), &[])).unwrap()
            else {
                panic!("not a pass")
            };
            assert_eq!(
                text,
                "3 control-plane DPUs: the uplinks and the host-facing port at 9216 in the OS \
                 and in HBN: the DPU of sc1, the DPU of sc2, the DPU of sc3"
            );

            // The first DPU lost the setting on one uplink, in the OS and in HBN; the second
            // has no host-facing port to read.
            let changed = [
                (
                    "10.10.248.55",
                    dpu(["1500", "9216", "9216"], ["1500", "9216", "9216"]),
                ),
                ("10.10.248.56", dpu(["9216", "9216", ""], ["9216"; 3])),
            ];
            let Outcome::Fail { observed, fix } =
                check_dpu(ctx.sd, true, &dpus(dir.path(), &changed)).unwrap()
            else {
                panic!("not a failure")
            };
            assert_eq!(
                observed,
                "the DPU of sc1: an MTU that is not 9216 on p0 (1500), p0_if in HBN (1500); \
                 could not read the ports of the DPU of sc2: no MTU for pf0hpf"
            );
            assert!(
                fix.starts_with("on the DPU, set the port's MTU to 9216"),
                "{fix}"
            );

            let missing = [("10.10.248.56", dpu(["9216", "9216", ""], ["9216"; 3]))];
            let err = check_dpu(ctx.sd, true, &dpus(dir.path(), &missing))
                .unwrap_err()
                .to_string();
            assert_eq!(
                err,
                "could not read the ports of the DPU of sc2: no MTU for pf0hpf"
            );

            let outcome = check_dpu(ctx.sd, false, &dpus(dir.path(), &[])).unwrap();
            assert!(matches!(&outcome, Outcome::Skip(why) if why.starts_with("no DPU")));
        });
    }
}
