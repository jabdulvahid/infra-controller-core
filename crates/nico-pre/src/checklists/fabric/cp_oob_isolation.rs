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

//! `fabric.cp-oob.isolation`: no site controller reaches the site controllers' own out-of-band
//! devices.
//!
//! The datacenter owns the out-of-band segment of the site controllers: their host BMCs, their
//! DPUs' BMCs and their DPUs' OOB ports. NICo is not to manage its own controllers, so no NICo
//! component reaches those devices, and the control-plane DPU never imports the route target of
//! that segment (`scripts/control-plane-dpu/control-plane-network.md`, the site controllers'
//! own out-of-band segment). When the datacenter carries the segment in a VRF whose routes the
//! control-plane VRF does import, the managed hosts' one for instance, the controllers' BMCs
//! are open to every control plane host and to whatever reaches them.
//!
//! The site definition does not state that segment's route target, so this is not read from a
//! file: each site controller tries a TCP connection to every `bmc`, `dpuBmc` and `dpuSsh`
//! address stated for the site controllers. A connection that is made, or refused, shows that
//! the device is reached. Silence is the state wanted.

use std::net::IpAddr;

use eyre::eyre;

use crate::harness::{Ctx, Outcome};
use crate::probe::{self, Runner, Target};
use crate::sitedef::SiteDef;

const HTTPS_PORT: u16 = 443;
const SSH_PORT: u16 = 22;

/// The program a site controller runs: for each `address,port` it is given, one line `address
/// port open|refused|silent`, in the order given. `refused` is a device that answered and has
/// the port closed; `silent` is no answer in three seconds, or no route.
const PROGRAM: &str = r#"
import socket, sys
from concurrent.futures import ThreadPoolExecutor

def look(target):
    address, port = target.rsplit(",", 1)
    s = socket.socket(socket.AF_INET6 if ":" in address else socket.AF_INET)
    s.settimeout(3)
    try:
        s.connect((address, int(port)))
        state = "open"
    except ConnectionRefusedError:
        state = "refused"
    except OSError:
        state = "silent"
    finally:
        s.close()
    return "%s %s %s" % (address, port, state)

with ThreadPoolExecutor(16) as pool:
    for line in pool.map(look, sys.argv[1:]):
        print(line)
"#;

const FIX: &str = "keep the site controllers' own out-of-band segment out of the control-plane \
                   VRF: the datacenter is not to export it with a route target the site \
                   controllers' DPUs import (the managed hosts' BMC target, or one listed in \
                   `fnn.routeTargetsToImport`). No NICo component is to reach the site \
                   controllers' own BMCs";

pub(super) fn run(ctx: &Ctx) -> eyre::Result<Outcome> {
    let control_plane_dpu = !ctx.decided("dpu-in-the-site-controllers", "no DPU");
    check(ctx.sd, control_plane_dpu, &probe::shared())
}

/// An out-of-band device of a site controller: whose it is, the key that states it, its
/// address and the port it is tried on.
#[derive(Debug, Clone, PartialEq)]
struct Device {
    controller: String,
    key: &'static str,
    address: IpAddr,
    port: u16,
}

fn devices(sd: &SiteDef) -> Vec<Device> {
    let mut out = Vec::new();
    for sc in &sd.hosts.site_controllers {
        let mut add = |key, address, port| {
            out.push(Device {
                controller: sc.host_name.clone(),
                key,
                address,
                port,
            });
        };
        add("bmc", sc.bmc, HTTPS_PORT);
        if let Some(address) = sc.dpu_bmc {
            add("dpuBmc", address, HTTPS_PORT);
        }
        if let Some(ssh) = &sc.dpu_ssh {
            add("dpuSsh", ssh.address, SSH_PORT);
        }
    }
    out
}

/// What a connection to a device did.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Reach {
    /// The connection was made.
    Open,
    /// The device answered and refused the connection.
    Refused,
    /// No answer: the state wanted.
    Silent,
}

/// What one site controller reaches: a [`Reach`] for each device, in their order.
fn ask(runner: &Runner, target: &Target, devices: &[Device]) -> Result<Vec<Reach>, String> {
    let targets: Vec<String> = devices
        .iter()
        .map(|d| format!("{},{}", d.address, d.port))
        .collect();
    let mut argv = vec!["python3", "-c", PROGRAM];
    argv.extend(targets.iter().map(String::as_str));
    let out = runner.run(target, &argv, None).map_err(|e| e.to_string())?;
    if out.status == 127 {
        return Err("`python3` is not installed there".to_string());
    }
    let reached: Vec<Reach> = out
        .stdout_text()
        .lines()
        .filter_map(|line| match line.split_whitespace().nth(2)? {
            "open" => Some(Reach::Open),
            "refused" => Some(Reach::Refused),
            "silent" => Some(Reach::Silent),
            _ => None,
        })
        .collect();
    if reached.len() != devices.len() {
        return Err(format!(
            "{} of {} addresses reported ({})",
            reached.len(),
            devices.len(),
            out.stderr_text().lines().next().unwrap_or("no message")
        ));
    }
    Ok(reached)
}

fn check(sd: &SiteDef, control_plane_dpu: bool, runner: &Runner) -> eyre::Result<Outcome> {
    if !control_plane_dpu {
        return Ok(Outcome::Skip(
            "no DPU: the rule is the control-plane DPU network's".to_string(),
        ));
    }
    let devices = devices(sd);
    // For each device, the site controllers that reach it, and whether a connection was made.
    let mut reached: Vec<(Vec<&str>, bool)> = vec![(Vec::new(), false); devices.len()];
    let (mut unread, mut asked) = (Vec::new(), 0);
    for sc in &sd.hosts.site_controllers {
        match ask(runner, &Target::Ssh(sc.host_name.clone()), &devices) {
            Err(e) => unread.push(format!("{}: {e}", sc.host_name)),
            Ok(got) => {
                asked += 1;
                for (slot, reach) in reached.iter_mut().zip(got) {
                    if reach != Reach::Silent {
                        slot.0.push(&sc.host_name);
                        slot.1 |= reach == Reach::Open;
                    }
                }
            }
        }
    }
    let mut findings: Vec<String> = devices
        .iter()
        .zip(&reached)
        .filter(|(_, (from, _))| !from.is_empty())
        .map(|(d, (from, open))| {
            format!(
                "`{}` of {} ({}) is reached from {} (port {} {})",
                d.key,
                d.controller,
                d.address,
                from.join(", "),
                d.port,
                if *open {
                    "answers"
                } else {
                    "refuses the connection"
                }
            )
        })
        .collect();
    if findings.is_empty() {
        if !unread.is_empty() {
            return Err(eyre!(
                "could not try the addresses from {}",
                unread.join("; ")
            ));
        }
        return Ok(Outcome::Pass(format!(
            "{asked} site controller{} none of the {} out-of-band addresses stated for the \
             site controllers (`bmc`, `dpuBmc`, `dpuSsh`)",
            if asked == 1 { " reaches" } else { "s reach" },
            devices.len()
        )));
    }
    // A site controller that could not be asked is said beside the findings, not left out.
    findings.extend(
        unread
            .iter()
            .map(|u| format!("could not try the addresses from {u}")),
    );
    Ok(Outcome::Fail {
        observed: findings.join("; "),
        fix: FIX.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::Example;

    /// What a site controller prints for the nine devices of the example, in their order: all
    /// silent but the addresses of `open` and of `refused`.
    fn answers(open: &[&str], refused: &[&str]) -> String {
        let mut lines = Vec::new();
        for n in 0..3 {
            for (address, port) in [
                (format!("10.10.248.{}", 49 + n), 443),
                (format!("10.10.248.{}", 52 + n), 443),
                (format!("10.10.248.{}", 55 + n), 22),
            ] {
                let state = if open.contains(&address.as_str()) {
                    "open"
                } else if refused.contains(&address.as_str()) {
                    "refused"
                } else {
                    "silent"
                };
                lines.push(format!("{address} {port} {state}"));
            }
        }
        lines.join("\n")
    }

    /// A stand-in `ssh`: each site controller prints what `by_name` gives for its `hostName`,
    /// and any other reaches nothing.
    fn site(dir: &std::path::Path, by_name: &[(&str, String)]) -> Runner {
        let path = dir.join("ssh");
        let case = |pattern: &str, out: &str| {
            format!("{pattern}) cat <<'NICO_EOF'\n{out}\nNICO_EOF\n;;\n")
        };
        let cases: String = by_name
            .iter()
            .map(|(name, out)| case(&format!("*\\ {name}\\ *"), out))
            .collect();
        probe::write_script(
            &path,
            &format!(
                "case \"$*\" in\n{cases}{}esac\nprintf '\\n@nico-pre-exit=0@\\n' >&2",
                case("*", &answers(&[], &[]))
            ),
        );
        Runner::default().with_ssh_program(path)
    }

    /// The devices tried are each site controller's host BMC and DPU BMC on the Redfish port
    /// and its DPU's OS on the SSH port.
    #[test]
    fn the_devices_are_the_out_of_band_addresses_of_the_site_controllers() {
        Example::new().with_ctx(|ctx| {
            let got: Vec<String> = devices(ctx.sd)
                .iter()
                .map(|d| format!("{} {} {}:{}", d.controller, d.key, d.address, d.port))
                .collect();
            assert_eq!(got.len(), 9, "{got:?}");
            assert_eq!(
                got[..3],
                [
                    "sc1 bmc 10.10.248.49:443",
                    "sc1 dpuBmc 10.10.248.52:443",
                    "sc1 dpuSsh 10.10.248.55:22"
                ]
            );
        });
    }

    /// Silence from every site controller passes. A device that answers, or refuses the
    /// connection, fails, named with the site controllers that reach it. With no DPU the check
    /// does not apply.
    #[test]
    fn a_site_controller_reaches_none_of_them() {
        Example::new().with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let Outcome::Pass(text) = check(ctx.sd, true, &site(dir.path(), &[])).unwrap() else {
                panic!("not a pass")
            };
            assert_eq!(
                text,
                "3 site controllers reach none of the 9 out-of-band addresses stated for the \
                 site controllers (`bmc`, `dpuBmc`, `dpuSsh`)"
            );

            // The second controller's segment is open to the control plane: its host BMC
            // answers the first and the third, and its DPU's OS refuses the first.
            let changed = [
                ("sc1", answers(&["10.10.248.50"], &["10.10.248.56"])),
                ("sc3", answers(&["10.10.248.50"], &[])),
            ];
            let Outcome::Fail { observed, fix } =
                check(ctx.sd, true, &site(dir.path(), &changed)).unwrap()
            else {
                panic!("not a failure")
            };
            assert_eq!(
                observed,
                "`bmc` of sc2 (10.10.248.50) is reached from sc1, sc3 (port 443 answers); \
                 `dpuSsh` of sc2 (10.10.248.56) is reached from sc1 (port 22 refuses the \
                 connection)"
            );
            assert!(
                fix.starts_with("keep the site controllers' own out-of-band segment out"),
                "{fix}"
            );

            let outcome = check(ctx.sd, false, &site(dir.path(), &[])).unwrap();
            assert!(matches!(&outcome, Outcome::Skip(why) if why.starts_with("no DPU")));
        });
    }

    /// A site controller without `python3`, or that reports fewer addresses than it was given,
    /// is an error alone, and is named beside a finding.
    #[test]
    fn what_cannot_be_tried_is_said() {
        Example::new().with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("ssh");
            probe::write_script(
                &path,
                "echo 'sh: python3: not found' >&2; printf '\\n@nico-pre-exit=127@\\n' >&2",
            );
            let err = check(ctx.sd, true, &Runner::default().with_ssh_program(path))
                .unwrap_err()
                .to_string();
            assert!(
                err.starts_with(
                    "could not try the addresses from sc1: `python3` is not installed there"
                ),
                "{err}"
            );

            let both = [
                ("sc1", "10.10.248.49 443 silent".to_string()),
                ("sc2", answers(&["10.10.248.50"], &[])),
            ];
            let Outcome::Fail { observed, .. } =
                check(ctx.sd, true, &site(dir.path(), &both)).unwrap()
            else {
                panic!("not a failure")
            };
            assert_eq!(
                observed,
                "`bmc` of sc2 (10.10.248.50) is reached from sc2 (port 443 answers); could not \
                 try the addresses from sc1: 1 of 9 addresses reported (no message)"
            );
        });
    }

    /// The real program, run on this host against ports on localhost: one that listens is
    /// open, one that does not is refused.
    #[test]
    fn the_program_tries_for_real() {
        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_err()
        {
            eprintln!("python3 is not installed here: the program was not run");
            return;
        }
        let here: IpAddr = "127.0.0.1".parse().unwrap();
        let listener = std::net::TcpListener::bind((here, 0)).unwrap();
        let open = listener.local_addr().unwrap().port();
        let closed = {
            let listener = std::net::TcpListener::bind((here, 0)).unwrap();
            listener.local_addr().unwrap().port()
        };
        let device = |port| Device {
            controller: "sc1".to_string(),
            key: "bmc",
            address: here,
            port,
        };
        let got = ask(
            &Runner::default(),
            &Target::Local,
            &[device(open), device(closed)],
        )
        .unwrap();
        assert_eq!(got, [Reach::Open, Reach::Refused]);
    }
}
