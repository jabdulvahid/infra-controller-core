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

//! `fabric.dpu.oob-address`: the OOB interface of each control-plane DPU's OS holds one address,
//! its own.
//!
//! A DPU's OS and its BMC share one management port. An address added by hand to the OS's OOB
//! interface stays until the DPU reboots, and when it is the address of another device, the
//! BMC's for one, two machines answer for it: the device that owns it is reached at some times
//! and not at others. A look from outside sees only the machine that wins at that moment, so
//! `fabric.cp-oob.addresses` finds this on some runs and not on others. This check asks the
//! DPU itself.
//!
//! The DPU's OS is logged in to over `dpuSsh`. The interface is the one the session arrived on,
//! whatever its name, and its own address is the one the session arrived at. Any other address
//! of the same family on that interface fails, whoever it belongs to. The mask of its own
//! address is compared with the `controlPlaneOob` prefix the address lies in.

use std::net::IpAddr;

use eyre::eyre;
use ipnet::IpNet;

use super::frr::{self, Sections};
use crate::harness::{Ctx, Outcome};
use crate::probe::{self, Runner};
use crate::sitedef::SiteDef;

/// What the DPU is asked: the address the session arrived at and the interface that holds it,
/// then every address of that interface that is not link-local.
const SCRIPT: &str = r#"s=$(echo "$SSH_CONNECTION" | cut -d' ' -f3)
dev=$(ip -o addr show to "$s" 2>/dev/null | awk '{print $2; exit}')
echo '@@nico-pre:session@@'
echo "$s $dev"
echo '@@nico-pre:addresses@@'
if [ -n "$dev" ]; then ip -o addr show dev "$dev" scope global 2>&1; fi
true
"#;

const FIX_EXTRA: &str = "on the DPU, remove the other address from the interface (`ip addr del`, \
                         from a session that arrived at the DPU's own address) and from whatever \
                         configures it: the DPU's OS answers for that address, so a device that \
                         owns it is out of reach at times";
const FIX_MASK: &str = "the mask the DPU's OS is given for its OOB address (its DHCP answer, or \
                        its own configuration), or the prefix in \
                        `network.segments.controlPlaneOob`";

pub(super) fn run(ctx: &Ctx) -> eyre::Result<Outcome> {
    let control_plane_dpu = !ctx.decided("dpu-in-the-site-controllers", "no DPU");
    check(ctx.sd, control_plane_dpu, &probe::shared())
}

/// What a DPU's OS said of the interface its session arrived on.
#[derive(Debug, PartialEq)]
struct Interface {
    name: String,
    /// The address the session arrived at, with the mask the interface has for it.
    own: IpNet,
    /// Every other address of the same family on the interface.
    others: Vec<IpNet>,
}

/// Reads what the script printed. `Err` says why the interface could not be read.
fn read(text: &Sections) -> Result<Interface, String> {
    let session = text.get("session").unwrap_or_default().trim();
    let mut words = session.split_whitespace();
    let own: IpAddr = words
        .next()
        .and_then(|a| a.parse().ok())
        .ok_or_else(|| "the session does not say which address it arrived at".to_string())?;
    let name = words
        .next()
        .ok_or_else(|| format!("no interface of the DPU holds {own}, where the session arrived"))?
        .to_string();
    // `ip -o addr show`: `3: oob_net0    inet 10.10.248.55/28 metric 1024 brd ... scope global ...`.
    let family = if own.is_ipv4() { "inet" } else { "inet6" };
    let held: Vec<IpNet> = text
        .get("addresses")
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace().skip(2);
            (words.next()? == family).then(|| words.next()?.parse::<IpNet>().ok())?
        })
        .collect();
    let Some(own) = held.iter().find(|net| net.addr() == own).copied() else {
        return Err(format!(
            "`{name}` does not list {own}, where the session arrived"
        ));
    };
    Ok(Interface {
        name,
        own,
        others: held.into_iter().filter(|net| *net != own).collect(),
    })
}

/// A finding about one DPU: whether it blocks, what was seen, and what to do. One finding has
/// no semicolon: the report splits a result there.
struct Finding {
    blocks: bool,
    observed: String,
    fix: &'static str,
}

/// What the site definition states at an address, for a sentence, or nothing.
fn stated_as(sd: &SiteDef, address: IpAddr) -> Option<String> {
    sd.hosts.site_controllers.iter().find_map(|sc| {
        let key = if sc.bmc == address {
            "bmc"
        } else if sc.dpu_bmc == Some(address) {
            "dpuBmc"
        } else if sc
            .dpu_ssh
            .as_ref()
            .is_some_and(|ssh| ssh.address == address)
        {
            "dpuSsh"
        } else {
            return None;
        };
        Some(format!("stated as `{key}` of {}", sc.host_name))
    })
}

fn judge(sd: &SiteDef, label: &str, interface: &Interface) -> Vec<Finding> {
    let mut findings = Vec::new();
    let (name, own) = (&interface.name, interface.own);
    if !interface.others.is_empty() {
        let others: Vec<String> = interface
            .others
            .iter()
            .map(|net| match stated_as(sd, net.addr()) {
                Some(whose) => format!("{net} ({whose})"),
                None => net.to_string(),
            })
            .collect();
        findings.push(Finding {
            blocks: true,
            observed: format!(
                "{label}: `{name}` holds its own {own} and also {}",
                others.join(", ")
            ),
            fix: FIX_EXTRA,
        });
    }
    let prefix = sd
        .network
        .segments
        .control_plane_oob
        .iter()
        .map(|s| s.prefix)
        .find(|p| p.contains(&own.addr()));
    if let Some(prefix) = prefix
        && prefix.prefix_len() != own.prefix_len()
    {
        findings.push(Finding {
            blocks: false,
            observed: format!(
                "{label}: its address {} has the mask /{} on `{name}`, and its control-plane \
                 OOB prefix is {prefix}",
                own.addr(),
                own.prefix_len()
            ),
            fix: FIX_MASK,
        });
    }
    findings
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
    let (mut findings, mut unread, mut held) = (Vec::new(), Vec::new(), Vec::new());
    for dpu in &dpus.read {
        let label = format!("the DPU of {}", dpu.controller.host_name);
        match frr::read(runner, &dpu.target, SCRIPT).and_then(|sections| read(&sections)) {
            Err(e) => unread.push(format!("{label}: {e}")),
            Ok(interface) => {
                let found = judge(sd, &label, &interface);
                if found.is_empty() {
                    held.push(format!("{label} ({} on {})", interface.own, interface.name));
                }
                findings.extend(found);
            }
        }
    }
    let note = frr::deferred_note(&dpus.deferred);
    if findings.is_empty() {
        if !unread.is_empty() {
            return Err(eyre!(
                "could not read the OOB interface of {}",
                unread.join("; ")
            ));
        }
        return Ok(Outcome::Pass(format!(
            "{} control-plane DPU{} one address on {} OOB interface: {}{note}",
            held.len(),
            if held.len() == 1 { " holds" } else { "s hold" },
            if held.len() == 1 { "its" } else { "their" },
            held.join(", ")
        )));
    }
    findings.sort_by_key(|f| !f.blocks);
    let blocks = findings.iter().any(|f| f.blocks);
    let mut observed: Vec<String> = findings.iter().map(|f| f.observed.clone()).collect();
    // A DPU that could not be read is said beside the findings, not left out.
    observed.extend(
        unread
            .iter()
            .map(|u| format!("could not read the OOB interface of {u}")),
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

    /// The three DPUs of the example, by `dpuSsh`. Their prefix is 10.10.248.48/28.
    const DPUS: [&str; 3] = ["10.10.248.55", "10.10.248.56", "10.10.248.57"];

    /// What a DPU prints for the script: its session arrived at `own`, on `oob_net0`, which
    /// lists `held` as `ip -o addr show` does, with an IPv6 address beside them.
    fn printed(own: &str, held: &[&str]) -> String {
        let lines: String = held
            .iter()
            .map(|net| {
                format!(
                    "3: oob_net0    inet {net} metric 1024 brd 10.10.248.63 scope global dynamic \
                     oob_net0\\       valid_lft 600sec preferred_lft 600sec\n"
                )
            })
            .collect();
        format!(
            "@@nico-pre:session@@\n{own} oob_net0\n@@nico-pre:addresses@@\n{lines}3: oob_net0    \
             inet6 2001:db8::55/64 scope global \\       valid_lft forever preferred_lft forever\n"
        )
    }

    /// A stand-in `ssh`: each DPU prints what `changed` gives for its address, and otherwise
    /// its own address alone with the mask of the prefix.
    fn site(dir: &std::path::Path, changed: &[(&str, String)]) -> Runner {
        let path = dir.join("ssh");
        let cases: String = DPUS
            .iter()
            .map(|address| {
                let out = changed
                    .iter()
                    .find(|(a, _)| a == address)
                    .map(|(_, out)| out.clone())
                    .unwrap_or_else(|| printed(address, &[&format!("{address}/28")]));
                format!("*@{address}*) cat <<'NICO_EOF'\n{out}\nNICO_EOF\n;;\n")
            })
            .collect();
        probe::write_script(
            &path,
            &format!("case \"$*\" in\n{cases}esac\nprintf '\\n@nico-pre-exit=0@\\n' >&2"),
        );
        Runner::default().with_ssh_program(path)
    }

    /// One address with the prefix's mask passes, an address of the other family aside. A
    /// second address fails whoever it belongs to, and says whose it is when the site
    /// definition states it; a wrong mask alone is a warning, and beside a failure comes after
    /// it.
    #[test]
    fn the_oob_interface_holds_one_address() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let Outcome::Pass(text) = check(ctx.sd, true, &site(dir.path(), &[])).unwrap() else {
                panic!("not a pass")
            };
            assert_eq!(
                text,
                "3 control-plane DPUs hold one address on their OOB interface: the DPU of sc1 \
                 (10.10.248.55/28 on oob_net0), the DPU of sc2 (10.10.248.56/28 on oob_net0), \
                 the DPU of sc3 (10.10.248.57/28 on oob_net0)"
            );

            // The first DPU holds its BMC's address, added by hand with a mask of its own; the
            // second an address nobody states; the third only has a wrong mask.
            let changed = [
                (
                    DPUS[0],
                    printed(DPUS[0], &["10.10.248.52/24", "10.10.248.55/28"]),
                ),
                (
                    DPUS[1],
                    printed(DPUS[1], &["10.10.248.56/28", "192.168.7.1/24"]),
                ),
                (DPUS[2], printed(DPUS[2], &["10.10.248.57/24"])),
            ];
            let Outcome::Fail { observed, fix } =
                check(ctx.sd, true, &site(dir.path(), &changed)).unwrap()
            else {
                panic!("not a failure")
            };
            assert_eq!(
                observed,
                "the DPU of sc1: `oob_net0` holds its own 10.10.248.55/28 and also \
                 10.10.248.52/24 (stated as `dpuBmc` of sc1); the DPU of sc2: `oob_net0` holds \
                 its own 10.10.248.56/28 and also 192.168.7.1/24; the DPU of sc3: its address \
                 10.10.248.57 has the mask /24 on `oob_net0`, and its control-plane OOB prefix \
                 is 10.10.248.48/28"
            );
            assert!(
                fix.starts_with("on the DPU, remove the other address")
                    && fix.contains("; the mask the DPU's OS is given"),
                "{fix}"
            );

            let mask = [(DPUS[2], printed(DPUS[2], &["10.10.248.57/24"]))];
            let outcome = check(ctx.sd, true, &site(dir.path(), &mask)).unwrap();
            assert!(
                matches!(&outcome, Outcome::Warn { observed, .. } if observed.starts_with("the DPU of sc3: its address")),
                "{outcome:?}"
            );
        });
    }

    /// With no DPU the check does not apply. A DPU that prints nothing, or whose session names
    /// no interface, is an error alone, and is named beside a finding.
    #[test]
    fn what_cannot_be_read_is_said() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let outcome = check(ctx.sd, false, &site(dir.path(), &[])).unwrap();
            assert!(matches!(&outcome, Outcome::Skip(why) if why.starts_with("no DPU")));

            let silent = [(DPUS[0], String::new())];
            let err = check(ctx.sd, true, &site(dir.path(), &silent))
                .unwrap_err()
                .to_string();
            assert!(
                err.starts_with("could not read the OOB interface of the DPU of sc1: no output"),
                "{err}"
            );

            let no_interface = "@@nico-pre:session@@\n10.10.248.55 \n@@nico-pre:addresses@@\n";
            let err = check(
                ctx.sd,
                true,
                &site(dir.path(), &[(DPUS[0], no_interface.to_string())]),
            )
            .unwrap_err()
            .to_string();
            assert_eq!(
                err,
                "could not read the OOB interface of the DPU of sc1: no interface of the DPU \
                 holds 10.10.248.55, where the session arrived"
            );

            let both = [
                (DPUS[0], String::new()),
                (
                    DPUS[1],
                    printed(DPUS[1], &["10.10.248.56/28", "192.168.7.1/24"]),
                ),
            ];
            let Outcome::Fail { observed, .. } =
                check(ctx.sd, true, &site(dir.path(), &both)).unwrap()
            else {
                panic!("not a failure")
            };
            assert!(
                observed
                    .contains("; could not read the OOB interface of the DPU of sc1: no output"),
                "{observed}"
            );
        });
    }
}
