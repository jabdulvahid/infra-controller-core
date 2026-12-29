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

//! `fabric.dpu.reach`: each control-plane DPU answers on the two addresses the site definition
//! gives for it, its OS over `dpuSsh` and its BMC at `dpuBmc`.
//!
//! The checks that read a DPU end in the same SSH error when it does not answer, each about
//! something else. This check says it once, and says which of three things is at fault. On a
//! BlueField DPU the OS and the BMC share one management port, while the server's own traffic
//! uses the data ports: a server that is reachable can have a DPU that is silent on both
//! addresses. The host BMC of the same server is asked too, only to tell that case (the DPU's
//! management port) from one where nothing in the controller's OOB prefix answers.
//!
//! The DPU's OS is asked with the `ssh` the other checks use, running `true`, so it fails when
//! they would. The BMCs are asked from this host with one `python3` program that connects to TCP
//! port 443 of each, the Redfish port: no login is made and no password is used.

use std::net::IpAddr;
use std::time::Duration;

use eyre::eyre;

use super::frr;
use crate::harness::{Ctx, Outcome};
use crate::probe::{self, Output, RunError, Runner, Target};
use crate::sitedef::{SiteController, SiteDef};

/// The port a BMC serves Redfish on.
const BMC_PORT: u16 = 443;

/// Seconds the program waits for one BMC to accept the connection.
const CONNECT_SECONDS: u64 = 3;

/// The program this host runs: one line per address, `<address>=ok` or `<address>=<why not>`.
/// The addresses are its arguments, parsed by the caller, so nothing but addresses reaches it.
const PROGRAM: &str = "import socket, sys
port, wait = int(sys.argv[1]), int(sys.argv[2])
for addr in sys.argv[3:]:
    try:
        socket.create_connection((addr, port), timeout=wait).close()
        print(addr + \"=ok\")
    except socket.timeout:
        print(addr + \"=timed out\")
    except OSError as e:
        print(addr + \"=\" + (e.strerror or str(e)).replace(\"\\n\", \" \"))
";

const FIX_PORT: &str = "the DPU's management port, which its OS and its BMC share: the cable, the \
                        switch port and its VLAN; if the addresses were handed out again (after \
                        a reboot), correct `dpuSsh` and `dpuBmc` in the site definition";
const FIX_PREFIX: &str = "the route from this host to that controller's OOB prefix, and the \
                          prefix's gateway";
const FIX_OS: &str = "the DPU's OS: that it is up, that `sshd` runs and that its OOB interface \
                      holds the `dpuSsh` address; the DPU's BMC is the way in";
const FIX_LOGIN: &str = "the user in `dpuSsh` and its password or key on the DPU";
const FIX_BMC: &str = "the DPU's BMC, or its address in `dpuBmc`";

pub(super) fn run(ctx: &Ctx) -> eyre::Result<Outcome> {
    let control_plane_dpu = !ctx.decided("dpu-in-the-site-controllers", "no DPU");
    check(ctx.sd, control_plane_dpu, &probe::shared(), &Target::Local)
}

/// What `ssh` to the DPU's OS showed.
#[derive(Debug, Clone, PartialEq)]
enum Ssh {
    Answers,
    /// The DPU answered and the login was not accepted, with what `ssh` said.
    Refused(String),
    /// Nothing answered, with what `ssh` said.
    Silent(String),
}

/// What a connection to a BMC's Redfish port showed: open, or why not.
type Port = Result<(), String>;

/// What `ssh` printed when no SSH server answered at the address.
const NO_ANSWER: [&str; 6] = [
    "timed out",
    "no route to host",
    "connection refused",
    "network is unreachable",
    "host is down",
    "connection reset",
];

/// The first line `ssh` printed, which carries its reason.
fn first_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("it printed no message")
        .to_string()
}

/// Reads the end of `ssh ... true`: a command that ran is a DPU that answers, whatever its
/// status; an `ssh` that failed is told apart by its message; anything else (no `ssh` on this
/// host, an address `ssh` would not take) is not a finding about the DPU.
fn ssh_answer(ran: Result<Output, RunError>) -> Result<Ssh, String> {
    match ran {
        Ok(_) => Ok(Ssh::Answers),
        Err(RunError::TimedOut { after, .. }) => {
            Ok(Ssh::Silent(format!("no answer in {}s", after.as_secs())))
        }
        Err(RunError::Ssh { stderr, .. }) => {
            let why = first_line(&stderr);
            let lower = stderr.to_ascii_lowercase();
            if NO_ANSWER.iter().any(|n| lower.contains(n)) {
                Ok(Ssh::Silent(why))
            } else {
                Ok(Ssh::Refused(why))
            }
        }
        Err(e) => Err(e.to_string()),
    }
}

/// How long the program may take for `n` addresses.
fn deadline(n: usize) -> Duration {
    Duration::from_secs(10 + (CONNECT_SECONDS + 1) * n as u64)
}

/// Asks TCP `port` of each address from `target` (this host), in the order given.
fn ports(
    runner: &Runner,
    target: &Target,
    port: u16,
    addresses: &[IpAddr],
) -> Result<Vec<Port>, String> {
    let runner = runner
        .clone()
        .with_timeout(runner.timeout().max(deadline(addresses.len())));
    let (port, wait) = (port.to_string(), CONNECT_SECONDS.to_string());
    let listed: Vec<String> = addresses.iter().map(IpAddr::to_string).collect();
    let mut argv = vec!["python3", "-c", PROGRAM, &port, &wait];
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
    listed
        .iter()
        .map(|address| {
            let answer = text
                .lines()
                .filter_map(|l| l.trim().split_once('='))
                .find(|(a, _)| a == address)
                .map(|(_, v)| v.trim().to_string());
            match answer.as_deref() {
                Some("ok") => Ok(Ok(())),
                Some(why) => Ok(Err(why.to_string())),
                None => Err(format!(
                    "the connection test printed nothing for {address} ({})",
                    first_line(&format!("{text}\n{}", out.stderr_text()))
                )),
            }
        })
        .collect()
}

/// What was asked of one site controller's DPU, and what answered.
struct Reading<'a> {
    controller: &'a SiteController,
    /// The DPU's OS, when `dpuSsh` is stated.
    ssh: Option<Ssh>,
    /// The DPU's BMC, when `dpuBmc` is stated.
    dpu_bmc: Option<Port>,
    /// The server's own BMC: the reference that tells a DPU apart from its surroundings.
    host_bmc: Port,
}

/// A finding about one DPU: whether it blocks, what was seen, and what to do.
#[derive(Debug, PartialEq)]
struct Finding {
    blocks: bool,
    observed: String,
    fix: &'static str,
}

/// What is wrong with the DPU of one controller, or nothing. One finding has no semicolon: the
/// report splits a result there, and the second part alone would lose the DPU it is about.
fn judge(r: &Reading) -> Option<Finding> {
    let sc = r.controller;
    let name = &sc.host_name;
    let fail = |observed: String, fix| {
        Some(Finding {
            blocks: true,
            observed,
            fix,
        })
    };
    let bmc_text = |bmc: IpAddr, why: &str| format!("{bmc}: {why}");
    match (&r.ssh, &r.dpu_bmc, sc.dpu_bmc) {
        (Some(Ssh::Silent(ssh)), Some(Err(bmc)), Some(at)) => {
            let both = format!(
                "the DPU of {name} answers neither on SSH ({ssh}) nor on its BMC ({})",
                bmc_text(at, bmc)
            );
            match &r.host_bmc {
                Ok(()) => fail(
                    format!("{both}, and the host BMC {} answers", sc.bmc),
                    FIX_PORT,
                ),
                Err(host) => fail(
                    format!(
                        "{both}, and the host BMC does not answer either ({})",
                        bmc_text(sc.bmc, host)
                    ),
                    FIX_PREFIX,
                ),
            }
        }
        (Some(Ssh::Silent(ssh)), Some(Ok(())), Some(at)) => fail(
            format!("the DPU of {name} does not answer on SSH ({ssh}), and its BMC {at} answers"),
            FIX_OS,
        ),
        (Some(Ssh::Silent(ssh)), _, _) => fail(
            format!(
                "the DPU of {name} does not answer on SSH ({ssh}), and no `dpuBmc` is stated to \
                 compare it with"
            ),
            FIX_OS,
        ),
        (Some(Ssh::Refused(why)), _, _) => fail(
            format!("the DPU of {name} answers on SSH and does not accept the login ({why})"),
            FIX_LOGIN,
        ),
        (ssh, Some(Err(bmc)), Some(at)) => Some(Finding {
            blocks: false,
            observed: format!(
                "the BMC of the DPU of {name} does not answer ({}){}",
                bmc_text(at, bmc),
                if ssh.is_some() {
                    ", and its OS answers on SSH"
                } else {
                    ""
                }
            ),
            fix: FIX_BMC,
        }),
        _ => None,
    }
}

/// What answered for a DPU that has no finding, for the result: `sc1 (SSH 10.0.0.5, BMC 10.0.0.2)`.
fn held(sc: &SiteController) -> String {
    let mut parts = Vec::new();
    if let Some(ssh) = &sc.dpu_ssh {
        parts.push(format!("SSH {}", ssh.address));
    }
    if let Some(bmc) = sc.dpu_bmc {
        parts.push(format!("BMC {bmc}"));
    }
    format!("{} ({})", sc.host_name, parts.join(", "))
}

/// The check: `local` is this host in production, a stand-in `ssh` in the tests.
fn check(
    sd: &SiteDef,
    control_plane_dpu: bool,
    runner: &Runner,
    local: &Target,
) -> eyre::Result<Outcome> {
    if !control_plane_dpu {
        return Ok(Outcome::Skip(
            "no DPU: the site controllers have no control-plane DPU to reach".to_string(),
        ));
    }
    // A controller that states neither address has nothing to ask: it is named, not read.
    let (stated, unstated): (Vec<&SiteController>, Vec<&SiteController>) = sd
        .hosts
        .site_controllers
        .iter()
        .partition(|sc| sc.dpu_ssh.is_some() || sc.dpu_bmc.is_some());
    let deferred: Vec<String> = unstated
        .iter()
        .map(|sc| format!("the DPU of {} (neither dpuSsh nor dpuBmc)", sc.host_name))
        .collect();
    let note = frr::deferred_note(&deferred);
    if stated.is_empty() {
        return Ok(Outcome::Skip(format!(
            "no site controller states dpuSsh or dpuBmc{note}"
        )));
    }
    // One run of the program for every BMC: each stated DPU BMC, then each host BMC.
    let mut addresses: Vec<IpAddr> = stated.iter().filter_map(|sc| sc.dpu_bmc).collect();
    addresses.extend(stated.iter().map(|sc| sc.bmc));
    let answers = ports(runner, local, BMC_PORT, &addresses)
        .map_err(|e| eyre!("could not test the BMC addresses from this host: {e}"))?;
    let port_of = |address: IpAddr| -> Port {
        addresses
            .iter()
            .position(|a| *a == address)
            .and_then(|i| answers.get(i).cloned())
            .unwrap_or_else(|| Err("not asked".to_string()))
    };
    let (mut findings, mut answering) = (Vec::new(), Vec::new());
    for sc in &stated {
        let ssh =
            match frr::ssh_target(sc) {
                Some(target) => Some(ssh_answer(runner.run(&target, &["true"], None)).map_err(
                    |e| eyre!("could not ask the DPU of {} over SSH: {e}", sc.host_name),
                )?),
                None => None,
            };
        let reading = Reading {
            controller: sc,
            ssh,
            dpu_bmc: sc.dpu_bmc.map(port_of),
            host_bmc: port_of(sc.bmc),
        };
        match judge(&reading) {
            Some(finding) => findings.push(finding),
            None => answering.push(held(sc)),
        }
    }
    if findings.is_empty() {
        return Ok(Outcome::Pass(format!(
            "{} control-plane DPU{} answer{} on the addresses stated: {}{note}",
            answering.len(),
            if answering.len() == 1 { "" } else { "s" },
            if answering.len() == 1 { "s" } else { "" },
            answering.join(", ")
        )));
    }
    // The findings that block come first; each fix is said once, in the order first needed.
    findings.sort_by_key(|f| !f.blocks);
    let blocks = findings.iter().any(|f| f.blocks);
    let observed = format!(
        "{}{note}",
        findings
            .iter()
            .map(|f| f.observed.as_str())
            .collect::<Vec<_>>()
            .join("; ")
    );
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
    use super::*;
    use crate::fixture::Example;

    /// A stand-in `ssh`. The run of the program (from "this host") prints `bmcs`; `ssh` to a DPU
    /// whose address is in `silent` ends as `ssh` does when nothing answers; to any other it runs.
    fn site(dir: &std::path::Path, bmcs: &str, silent: &[&str]) -> Runner {
        let path = dir.join("ssh");
        let unanswered: String = silent
            .iter()
            .map(|a| {
                format!(
                    "*@{a}*) echo 'ssh: connect to host {a} port 22: Connection timed out' >&2; \
                     exit 255 ;;\n"
                )
            })
            .collect();
        probe::write_script(
            &path,
            &format!(
                "case \"$*\" in\n\
                 *python3*) cat <<'NICO_EOF'\n{bmcs}\nNICO_EOF\n\
                 printf '\\n@nico-pre-exit=0@\\n' >&2 ;;\n\
                 {unanswered}\
                 *) printf '\\n@nico-pre-exit=0@\\n' >&2 ;;\n\
                 esac"
            ),
        );
        Runner::default().with_ssh_program(path)
    }

    fn this_host() -> Target {
        Target::Ssh("stage".to_string())
    }

    /// What the program prints when every BMC of the example answers, with `changed` in place of
    /// the lines of the addresses it names.
    fn bmcs(changed: &[(&str, &str)]) -> String {
        [
            "10.10.248.52",
            "10.10.248.53",
            "10.10.248.54",
            "10.10.248.49",
            "10.10.248.50",
            "10.10.248.51",
        ]
        .iter()
        .map(|a| {
            let answer = changed
                .iter()
                .find(|(at, _)| at == a)
                .map_or("ok", |(_, why)| why);
            format!("{a}={answer}")
        })
        .collect::<Vec<_>>()
        .join("\n")
    }

    fn ssh_failed(stderr: &str) -> Result<Output, RunError> {
        Err(RunError::Ssh {
            destination: "ubuntu@10.10.248.55".to_string(),
            stderr: stderr.to_string(),
        })
    }

    /// An `ssh` that ran is a DPU that answers; one that found nothing there is silent, with its
    /// reason; one refused at the login answered; a failure of this host is not a finding.
    #[test]
    fn what_ssh_said_is_read() {
        let ran = Output {
            status: 0,
            stdout: Vec::new(),
            stderr: Vec::new(),
            truncated: false,
            command_line: String::new(),
        };
        assert_eq!(ssh_answer(Ok(ran)), Ok(Ssh::Answers));
        for why in [
            "ssh: connect to host 10.10.248.55 port 22: Connection timed out",
            "ssh: connect to host 10.10.248.55 port 22: No route to host",
            "ssh: connect to host 10.10.248.55 port 22: Connection refused",
        ] {
            assert_eq!(
                ssh_answer(ssh_failed(&format!("\n{why}\n"))),
                Ok(Ssh::Silent(why.to_string())),
                "{why}"
            );
        }
        assert_eq!(
            ssh_answer(ssh_failed(
                "ubuntu@10.10.248.55: Permission denied (publickey,password)."
            )),
            Ok(Ssh::Refused(
                "ubuntu@10.10.248.55: Permission denied (publickey,password).".to_string()
            ))
        );
        assert_eq!(
            ssh_answer(Err(RunError::TimedOut {
                command_line: "ssh".to_string(),
                after: Duration::from_secs(30),
            })),
            Ok(Ssh::Silent("no answer in 30s".to_string()))
        );
        let err = ssh_answer(Err(RunError::NotFound {
            program: "ssh".to_string(),
        }))
        .unwrap_err();
        assert!(err.contains("`ssh` is not installed on this host"), "{err}");
    }

    /// The real program, run on this host: a port that is listened on is open, one that is not
    /// is closed with the reason the system gives.
    #[test]
    fn the_program_connects_for_real() {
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
        let got = ports(&Runner::default(), &Target::Local, open, &[here]).unwrap();
        assert_eq!(got, [Ok(())]);
        drop(listener);
        let got = ports(&Runner::default(), &Target::Local, open, &[here]).unwrap();
        let [Err(why)] = got.as_slice() else {
            panic!("{got:?}")
        };
        assert!(why.to_ascii_lowercase().contains("refused"), "{why}");
    }

    /// Every DPU that answers on both addresses passes, naming them.
    #[test]
    fn dpus_that_answer_pass_naming_their_addresses() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let outcome = check(
                ctx.sd,
                true,
                &site(dir.path(), &bmcs(&[]), &[]),
                &this_host(),
            );
            let Outcome::Pass(text) = outcome.unwrap() else {
                panic!("not a pass")
            };
            assert_eq!(
                text,
                "3 control-plane DPUs answer on the addresses stated: \
                 sc1 (SSH 10.10.248.55, BMC 10.10.248.52), \
                 sc2 (SSH 10.10.248.56, BMC 10.10.248.53), \
                 sc3 (SSH 10.10.248.57, BMC 10.10.248.54)"
            );
        });
    }

    /// Each way a DPU does not answer is told apart by what else answers, with its own fix.
    #[test]
    fn a_silent_dpu_is_told_apart_by_what_else_answers() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let run = |changed: &[(&str, &str)], silent: &[&str]| {
                check(
                    ctx.sd,
                    true,
                    &site(dir.path(), &bmcs(changed), silent),
                    &this_host(),
                )
                .unwrap()
            };
            let ssh = "ssh: connect to host 10.10.248.55 port 22: Connection timed out";

            // The OS and the BMC of the DPU are silent, the host BMC answers: the shared port.
            let Outcome::Fail { observed, fix } =
                run(&[("10.10.248.52", "timed out")], &["10.10.248.55"])
            else {
                panic!("not a failure")
            };
            assert_eq!(
                observed,
                format!(
                    "the DPU of sc1 answers neither on SSH ({ssh}) nor on its BMC \
                     (10.10.248.52: timed out), and the host BMC 10.10.248.49 answers"
                )
            );
            assert!(fix.starts_with("the DPU's management port"), "{fix}");
            assert!(fix.contains("correct `dpuSsh` and `dpuBmc`"), "{fix}");

            // The host BMC is silent too: the controller's OOB prefix.
            let Outcome::Fail { observed, fix } = run(
                &[
                    ("10.10.248.52", "timed out"),
                    ("10.10.248.49", "No route to host"),
                ],
                &["10.10.248.55"],
            ) else {
                panic!("not a failure")
            };
            assert!(
                observed.ends_with(
                    "and the host BMC does not answer either (10.10.248.49: No route to host)"
                ),
                "{observed}"
            );
            assert!(fix.contains("OOB prefix"), "{fix}");

            // Only the OS is silent: the DPU's OS, with its BMC as the way in.
            let Outcome::Fail { observed, fix } = run(&[], &["10.10.248.55"]) else {
                panic!("not a failure")
            };
            assert_eq!(
                observed,
                format!(
                    "the DPU of sc1 does not answer on SSH ({ssh}), and its BMC 10.10.248.52 \
                     answers"
                )
            );
            assert!(fix.contains("`sshd`"), "{fix}");

            // Only the BMC is silent: a warning, since no fabric check needs it.
            let Outcome::Warn { observed, fix } =
                run(&[("10.10.248.53", "Connection refused")], &[])
            else {
                panic!("not a warning")
            };
            assert_eq!(
                observed,
                "the BMC of the DPU of sc2 does not answer (10.10.248.53: Connection refused), \
                 and its OS answers on SSH"
            );
            assert!(fix.contains("`dpuBmc`"), "{fix}");

            // A warning beside a failure: the failure first, each fix once.
            let Outcome::Fail { observed, fix } =
                run(&[("10.10.248.53", "timed out")], &["10.10.248.57"])
            else {
                panic!("not a failure")
            };
            let (first, second) = observed.split_once("; ").unwrap();
            assert!(
                first.starts_with("the DPU of sc3 does not answer on SSH"),
                "{observed}"
            );
            assert!(
                second.starts_with("the BMC of the DPU of sc2"),
                "{observed}"
            );
            assert!(
                fix.contains("`sshd`") && fix.contains("; the DPU's BMC"),
                "{fix}"
            );
        });
    }

    /// A DPU that answers and refuses the login is a failure about the login.
    #[test]
    fn a_refused_login_is_its_own_finding() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let reading = Reading {
                controller: &ctx.sd.hosts.site_controllers[0],
                ssh: Some(Ssh::Refused("Permission denied (password).".to_string())),
                dpu_bmc: Some(Ok(())),
                host_bmc: Ok(()),
            };
            let finding = judge(&reading).unwrap();
            assert!(finding.blocks);
            assert_eq!(
                finding.observed,
                "the DPU of sc1 answers on SSH and does not accept the login (Permission denied \
                 (password).)"
            );
            assert_eq!(finding.fix, FIX_LOGIN);
        });
    }

    /// With no DPU the check does not apply; a controller that states only one address is asked
    /// on that one; one that states neither is named.
    #[test]
    fn only_the_stated_addresses_are_asked() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let outcome = check(ctx.sd, false, &site(dir.path(), "", &[]), &this_host()).unwrap();
            let Outcome::Skip(why) = outcome else {
                panic!("not skipped")
            };
            assert!(why.starts_with("no DPU"), "{why}");
        });
        let example = Example::new();
        example.splice(
            "site-def.yaml",
            "dpuSsh: { address: 10.10.248.56, user: ubuntu },",
            "",
        );
        example.splice(
            "site-def.yaml",
            "bmc: 10.10.248.51, dpuBmc: 10.10.248.54,",
            "bmc: 10.10.248.51,",
        );
        example.splice(
            "site-def.yaml",
            "dpuSsh: { address: 10.10.248.57, user: ubuntu },",
            "",
        );
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let answers = "10.10.248.52=ok\n10.10.248.53=ok\n10.10.248.49=ok\n10.10.248.50=ok";
            let outcome = check(ctx.sd, true, &site(dir.path(), answers, &[]), &this_host());
            let Outcome::Pass(text) = outcome.unwrap() else {
                panic!("not a pass")
            };
            assert_eq!(
                text,
                "2 control-plane DPUs answer on the addresses stated: \
                 sc1 (SSH 10.10.248.55, BMC 10.10.248.52), sc2 (BMC 10.10.248.53); \
                 deferred: the DPU of sc3 (neither dpuSsh nor dpuBmc)"
            );
        });
    }

    /// A program that could not run, or that printed nothing for an address, is an error and
    /// not a verdict on the DPUs.
    #[test]
    fn an_answer_that_is_missing_is_an_error() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let err = check(
                ctx.sd,
                true,
                &site(dir.path(), "10.10.248.52=ok", &[]),
                &this_host(),
            )
            .unwrap_err()
            .to_string();
            assert!(
                err.contains("could not test the BMC addresses from this host")
                    && err.contains("printed nothing for 10.10.248.53"),
                "{err}"
            );
        });
    }
}
