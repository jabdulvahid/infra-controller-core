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

//! `fabric.clock.skew`: the clock of each site controller, and of each control-plane DPU the site
//! definition gives `dpuSsh` for, agrees with the clock of the host `nico-pre` runs on.
//!
//! A machine whose clock is wrong takes a certificate as not yet valid or as expired, and what
//! fails then does not name the clock. A DPU has no time source unless one is set up for it, and
//! its clock can be a day or a year off while its site controller's is right.
//!
//! Each machine is asked over SSH for its time in seconds, and this host's clock is read just
//! before and just after the call. The machine read its clock somewhere between the two, so only
//! the part of a difference that lies outside that window is counted: a login that takes long
//! widens the window and cannot make a clock look wrong.
//!
//! The reference is this host's clock, unless `--time-reference` names a time server: this host
//! then asks that server once (one SNTP exchange, by a `python3` program), and every clock, this
//! host's included, is compared with the server's time. The result always says which reference
//! was used. Whether a machine has a time source of its own is not looked at.

use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use eyre::eyre;

use super::frr;
use crate::harness::{Ctx, Outcome};
use crate::probe::{self, Runner, Target};
use crate::sitedef::SiteDef;

/// A clock this many seconds off, or more, fails. A machine that keeps time over the network is
/// within milliseconds; a certificate's start is put only half a minute in the past.
const LIMIT_SECONDS: f64 = 5.0;

/// The port of a time server.
const NTP_PORT: u16 = 123;

/// The program this host runs for a time server: one SNTP exchange, asked again once when no
/// answer comes. It prints how far the server's time is from this host's (`offset`, in seconds,
/// positive when the server is ahead), its stratum and its leap indicator, or why it has none.
/// The server and the port are its arguments, checked by the caller.
const REFERENCE_PROGRAM: &str = r#"import socket, struct, sys, time
server, port = sys.argv[1], int(sys.argv[2])
def stamp(b):
    sec, frac = struct.unpack("!II", b)
    return sec - 2208988800 + frac / 2**32
try:
    info = socket.getaddrinfo(server, port, type=socket.SOCK_DGRAM)[0]
    s = socket.socket(info[0], socket.SOCK_DGRAM)
    s.settimeout(3)
    data = None
    for attempt in (1, 2):
        sent = time.time()
        s.sendto(b"\x23" + bytes(47), info[4])
        try:
            data, _ = s.recvfrom(512)
            back = time.time()
            break
        except socket.timeout:
            pass
    if data is None:
        print("error=no answer to two tries of 3 seconds")
    elif len(data) < 48:
        print("error=a reply of %d bytes" % len(data))
    else:
        received, replied = stamp(data[32:40]), stamp(data[40:48])
        print("offset=%.3f" % (((received - sent) + (replied - back)) / 2))
        print("stratum=%d" % data[1])
        print("leap=%d" % (data[0] >> 6))
except Exception as e:
    print("error=" + str(e).replace("\n", " "))
"#;

static REFERENCE: OnceLock<Option<String>> = OnceLock::new();

/// Sets the time server of `--time-reference`, from the command line. Set once, before the
/// checklist runs; without it the reference is this host's clock.
pub(super) fn configure(server: Option<String>) {
    REFERENCE.set(server).ok();
}

/// The machine's time, in whole seconds since the epoch, after its marker.
const SCRIPT: &str = "echo '@@nico-pre:clock@@'\ndate -u +%s\n";

pub(super) fn run(ctx: &Ctx) -> eyre::Result<Outcome> {
    let control_plane_dpu = !ctx.decided("dpu-in-the-site-controllers", "no DPU");
    let server = REFERENCE.get().cloned().flatten();
    check(
        ctx.sd,
        control_plane_dpu,
        &probe::shared(),
        server.as_deref().map(|s| (s, NTP_PORT)),
        &Target::Local,
    )
}

/// How far the time of `server` is from this host's clock, in seconds, positive when the
/// server is ahead: asked from `local` (this host). A server that does not answer, or that says
/// it is not synchronised, is no reference.
fn reference_offset(
    runner: &Runner,
    local: &Target,
    server: &str,
    port: u16,
) -> Result<f64, String> {
    // The name reaches a program's arguments: only a host name or an address does.
    if server.is_empty()
        || !server
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || ".:-_".contains(c))
    {
        return Err("it is not a host name or an address".to_string());
    }
    let port = port.to_string();
    let out = match runner.run(
        local,
        &["python3", "-c", REFERENCE_PROGRAM, server, &port],
        None,
    ) {
        Err(probe::RunError::NotFound { .. }) => {
            return Err("`python3` is not installed on this host".to_string());
        }
        other => other.map_err(|e| e.to_string())?,
    };
    if out.status == 127 {
        return Err("`python3` is not installed on this host".to_string());
    }
    let text = out.stdout_text();
    let value = |key: &str| {
        text.lines()
            .find_map(|l| l.trim().strip_prefix(key))
            .map(str::to_string)
    };
    if let Some(why) = value("error=") {
        return Err(why);
    }
    let number = |key: &str| value(key).and_then(|v| v.parse::<f64>().ok());
    let (Some(offset), Some(stratum), Some(leap)) =
        (number("offset="), number("stratum="), number("leap="))
    else {
        return Err(format!(
            "the program printed `{}`",
            text.lines().next().unwrap_or("nothing").trim()
        ));
    };
    if !(1.0..=15.0).contains(&stratum) || leap == 3.0 {
        return Err(format!(
            "it is not synchronised (stratum {stratum:.0}, leap indicator {leap:.0})"
        ));
    }
    Ok(offset)
}

/// This host's clock, in seconds since the epoch.
fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// How far a machine's clock is off at the least, in seconds: negative when it is behind this
/// host's, positive when ahead, zero when the reading fits the window. `before` and `after` are
/// this host's clock around the call; `reading` is the machine's whole second, so its clock stood
/// somewhere in that second.
fn least_difference(before: f64, after: f64, reading: i64) -> f64 {
    let (from, to) = (reading as f64, reading as f64 + 1.0);
    if to < before {
        to - before
    } else if from > after {
        from - after
    } else {
        0.0
    }
}

/// A length of time as a person says it: the two largest units that are not zero.
fn span(seconds: f64) -> String {
    let s = seconds.abs().round() as u64;
    let (days, hours, minutes, secs) = (s / 86_400, s % 86_400 / 3_600, s % 3_600 / 60, s % 60);
    if days > 0 {
        format!("{days} day{} {hours} h", if days == 1 { "" } else { "s" })
    } else if hours > 0 {
        format!("{hours} h {minutes} min")
    } else if minutes > 0 {
        format!("{minutes} min {secs} s")
    } else {
        format!("{secs} s")
    }
}

/// A time in seconds since the epoch, as a date and time in UTC.
fn utc(seconds: i64) -> String {
    chrono::DateTime::from_timestamp(seconds, 0).map_or_else(
        || format!("{seconds} s since 1970"),
        |t| t.format("%Y-%m-%d %H:%M:%S UTC").to_string(),
    )
}

/// The machines to ask: each site controller over SSH to its `hostName`, and its DPU over
/// `dpuSsh` when the site has control-plane DPUs. The DPUs without `dpuSsh` are named for the
/// result.
fn machines(sd: &SiteDef, control_plane_dpu: bool) -> (Vec<(String, Target)>, Vec<String>) {
    let mut out: Vec<(String, Target)> = sd
        .hosts
        .site_controllers
        .iter()
        .map(|sc| (sc.host_name.clone(), Target::Ssh(sc.host_name.clone())))
        .collect();
    let mut deferred = Vec::new();
    if control_plane_dpu {
        let dpus = frr::dpus(sd);
        out.extend(
            dpus.read
                .into_iter()
                .map(|d| (format!("the DPU of {}", d.controller.host_name), d.target)),
        );
        deferred = dpus.deferred;
    }
    (out, deferred)
}

/// Asks one machine for its time: this host's clock before and after, and the machine's second.
fn ask(runner: &Runner, target: &Target) -> Result<(f64, f64, i64), String> {
    let before = now();
    let sections = frr::read(runner, target, SCRIPT)?;
    let after = now();
    let printed = sections.get("clock").unwrap_or_default().trim();
    let reading = printed
        .parse::<i64>()
        .map_err(|_| format!("it printed `{printed}` for its time"))?;
    Ok((before, after, reading))
}

/// The check. `reference` is the time server of `--time-reference` and its port, or nothing for
/// this host's clock; `local` is this host in production, a stand-in `ssh` in the tests.
fn check(
    sd: &SiteDef,
    control_plane_dpu: bool,
    runner: &Runner,
    reference: Option<(&str, u16)>,
    local: &Target,
) -> eyre::Result<Outcome> {
    // The reference, and how far it is from this host's clock: every reading is compared with
    // this host's clock moved by that much.
    let (shift, named) = match reference {
        None => (0.0, "this host's clock".to_string()),
        Some((server, port)) => {
            let shift = reference_offset(runner, local, server, port).map_err(|e| {
                eyre!("could not read the time reference {server} from this host: {e}")
            })?;
            (shift, format!("the time server {server}"))
        }
    };
    let (machines, deferred) = machines(sd, control_plane_dpu);
    // What is off: the machine, its reading, the reference's time then, and the difference.
    let mut off: Vec<(&str, i64, f64, f64)> = Vec::new();
    let (mut unreached, mut held) = (Vec::new(), Vec::new());
    // With a time server as the reference, this host's own clock is compared with it too.
    if reference.is_some() {
        if shift.abs() >= LIMIT_SECONDS {
            let here = now();
            off.push(("this host", here as i64, here + shift, -shift));
        } else {
            held.push("this host");
        }
    }
    for (label, target) in &machines {
        match ask(runner, target) {
            Err(e) => unreached.push(format!("{label}: {e}")),
            Ok((before, after, reading)) => {
                let difference = least_difference(before + shift, after + shift, reading);
                if difference.abs() >= LIMIT_SECONDS {
                    off.push((label.as_str(), reading, after + shift, difference));
                } else {
                    held.push(label.as_str());
                }
            }
        }
    }
    let note = frr::deferred_note(&deferred);
    if off.is_empty() {
        if !unreached.is_empty() {
            return Err(eyre!(
                "could not read the clock of {}",
                unreached.join("; ")
            ));
        }
        return Ok(Outcome::Pass(format!(
            "reference: {named}; {} machines within {LIMIT_SECONDS:.0} s of it: {}{note}",
            held.len(),
            held.join(", ")
        )));
    }
    let mut findings = vec![format!("reference: {named}")];
    findings.extend(
        off.iter()
            .map(|(label, reading, reference_time, difference)| {
                format!(
                    "{label}: its clock reads {}, {} {} the reference ({})",
                    utc(*reading),
                    span(*difference),
                    if *difference < 0.0 {
                        "behind"
                    } else {
                        "ahead of"
                    },
                    utc(*reference_time as i64)
                )
            }),
    );
    // With this host's clock as the reference, every machine off by about the same amount
    // points at this host's clock as the likelier one to be wrong.
    let spread = off
        .iter()
        .map(|(.., d)| *d)
        .fold((f64::MAX, f64::MIN), |(lo, hi), d| (lo.min(d), hi.max(d)));
    let this_host_suspect = reference.is_none()
        && off.len() > 1
        && held.is_empty()
        && spread.1 - spread.0 < LIMIT_SECONDS;
    if this_host_suspect {
        findings.push(
            "every machine differs from this host by about the same amount, so this host's \
             clock may be the one that is wrong"
                .to_string(),
        );
    }
    // A machine that could not be asked is said beside the ones that are off, not left out.
    findings.extend(
        unreached
            .iter()
            .map(|u| format!("could not read the clock of {u}")),
    );
    Ok(Outcome::Fail {
        observed: format!("{}{note}", findings.join("; ")),
        fix: format!(
            "set the clock of each machine named and give it a time source, a client that \
             reaches the site's time servers{}: with a wrong clock a certificate looks not yet \
             valid, or expired",
            if this_host_suspect {
                "; check this host's own clock first, or name a time server with \
                 `--time-reference`"
            } else {
                ""
            }
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::Example;

    /// A stand-in `ssh`: every machine prints this host's time, but for those whose `ssh`
    /// destination matches a pattern of `shifted`, which print it moved by that many seconds
    /// (or, for a shift that is not a number, print the text itself). The run of the time
    /// server program (from "this host") prints `server`.
    fn site_with(dir: &std::path::Path, shifted: &[(&str, &str)], server: &str) -> Runner {
        let path = dir.join("ssh");
        let cases: String = shifted
            .iter()
            .map(|(pattern, shift)| {
                let print = if shift.parse::<i64>().is_ok() {
                    format!("echo $(( $(date -u +%s) + ({shift}) ))")
                } else {
                    format!("echo '{shift}'")
                };
                format!("{pattern}) echo '@@nico-pre:clock@@'; {print} ;;\n")
            })
            .collect();
        probe::write_script(
            &path,
            &format!(
                "case \"$*\" in\n\
                 *python3*) cat <<'NICO_EOF'\n{server}\nNICO_EOF\n;;\n\
                 {cases}\
                 *) echo '@@nico-pre:clock@@'; date -u +%s ;;\n\
                 esac\n\
                 printf '\\n@nico-pre-exit=0@\\n' >&2"
            ),
        );
        Runner::default().with_ssh_program(path)
    }

    fn site(dir: &std::path::Path, shifted: &[(&str, &str)]) -> Runner {
        site_with(dir, shifted, "")
    }

    fn this_host() -> Target {
        Target::Ssh("stage".to_string())
    }

    /// The check with this host's clock as the reference.
    fn by_this_host(sd: &SiteDef, dpus: bool, runner: &Runner) -> eyre::Result<Outcome> {
        check(sd, dpus, runner, None, &this_host())
    }

    /// Only the part of a difference outside the window of the call counts, in either
    /// direction, and the machine's whole second is given its full width.
    #[test]
    fn a_difference_is_counted_outside_the_window_of_the_call() {
        // The call ran from 1000.0 to 1004.0 on this host's clock.
        let difference = |reading| least_difference(1000.0, 1004.0, reading);
        for inside in [999, 1000, 1002, 1004] {
            assert_eq!(difference(inside), 0.0, "{inside}");
        }
        assert_eq!(difference(989), -10.0);
        assert_eq!(difference(1011), 7.0);
    }

    #[test]
    fn a_length_of_time_is_said_in_its_two_largest_units() {
        assert_eq!(span(7.4), "7 s");
        assert_eq!(span(-192.0), "3 min 12 s");
        assert_eq!(span(100_260.0), "1 day 3 h");
        assert_eq!(span(-33_904_800.0), "392 days 10 h");
        assert_eq!(span(3_600.0), "1 h 0 min");
        assert_eq!(utc(1_764_674_440), "2025-12-02 11:20:40 UTC");
    }

    /// Machines whose clocks agree with this host's pass, naming them and the reference; one
    /// that is behind or ahead fails saying what its clock reads, by how much and in which
    /// direction.
    #[test]
    fn a_clock_that_is_off_fails_with_what_it_reads() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let outcome = by_this_host(ctx.sd, true, &site(dir.path(), &[])).unwrap();
            let Outcome::Pass(text) = outcome else {
                panic!("not a pass")
            };
            assert_eq!(
                text,
                "reference: this host's clock; 6 machines within 5 s of it: sc1, sc2, sc3, the \
                 DPU of sc1, the DPU of sc2, the DPU of sc3"
            );

            let behind = [("*ubuntu@10.10.248.56*", "-100260")];
            let Outcome::Fail { observed, fix } =
                by_this_host(ctx.sd, true, &site(dir.path(), &behind)).unwrap()
            else {
                panic!("not a failure")
            };
            assert!(
                observed.starts_with(
                    "reference: this host's clock; the DPU of sc2: its clock reads 20"
                ) && observed.contains(" UTC, 1 day 3 h behind the reference (20")
                    && observed.matches("; ").count() == 1,
                "{observed}"
            );
            assert!(
                fix.contains("time source") && !fix.contains("this host's own"),
                "{fix}"
            );

            // Half an hour past two days: the count leaves out the time the call took.
            let ahead = [("*\" sc1 \"*", "174600")];
            let Outcome::Fail { observed, .. } =
                by_this_host(ctx.sd, true, &site(dir.path(), &ahead)).unwrap()
            else {
                panic!("not a failure")
            };
            assert!(
                observed.contains("; sc1: its clock reads 20")
                    && observed.contains(" UTC, 2 days 0 h ahead of the reference (20"),
                "{observed}"
            );
        });
    }

    /// When every machine is off by the same amount, this host's clock is named as the likelier
    /// one; a machine that cannot be read is said beside those that are off, and alone it is an
    /// error; with no DPU only the controllers are asked.
    #[test]
    fn what_cannot_be_compared_is_said() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let all = [("*", "-7200")];
            let Outcome::Fail { observed, fix } =
                by_this_host(ctx.sd, false, &site(dir.path(), &all)).unwrap()
            else {
                panic!("not a failure")
            };
            assert_eq!(
                observed.matches("behind the reference").count(),
                3,
                "{observed}"
            );
            assert!(
                observed.ends_with("so this host's clock may be the one that is wrong"),
                "{observed}"
            );
            assert!(
                fix.ends_with("or expired") && fix.contains("`--time-reference`"),
                "{fix}"
            );

            let mixed = [
                ("*ubuntu@10.10.248.55*", "soon"),
                ("*ubuntu@10.10.248.56*", "-600"),
            ];
            let Outcome::Fail { observed, .. } =
                by_this_host(ctx.sd, true, &site(dir.path(), &mixed)).unwrap()
            else {
                panic!("not a failure")
            };
            assert!(
                observed.contains("the DPU of sc2: its clock reads")
                    && observed.ends_with(
                        "could not read the clock of the DPU of sc1: it printed `soon` for its \
                         time"
                    ),
                "{observed}"
            );

            let err = by_this_host(ctx.sd, true, &site(dir.path(), &mixed[..1]))
                .unwrap_err()
                .to_string();
            assert_eq!(
                err,
                "could not read the clock of the DPU of sc1: it printed `soon` for its time"
            );

            let Outcome::Pass(text) = by_this_host(ctx.sd, false, &site(dir.path(), &[])).unwrap()
            else {
                panic!("not a pass")
            };
            assert_eq!(
                text,
                "reference: this host's clock; 3 machines within 5 s of it: sc1, sc2, sc3"
            );
        });
    }

    /// With a time server as the reference, every clock is compared with the server's time,
    /// this host's included, and the result names the server. A server that is not
    /// synchronised, or that does not answer, is no reference: an error, not a verdict.
    #[test]
    fn a_time_server_named_on_the_command_line_is_the_reference() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let run = |answer: &str| {
                check(
                    ctx.sd,
                    false,
                    &site_with(dir.path(), &[], answer),
                    Some(("time.example", 123)),
                    &this_host(),
                )
            };
            let Outcome::Pass(text) = run("offset=0.210\nstratum=2\nleap=0").unwrap() else {
                panic!("not a pass")
            };
            assert_eq!(
                text,
                "reference: the time server time.example; 4 machines within 5 s of it: this \
                 host, sc1, sc2, sc3"
            );

            // The server is an hour ahead of this host, and of the machines that agree with it.
            let Outcome::Fail { observed, fix } =
                run("offset=3600.000\nstratum=2\nleap=0").unwrap()
            else {
                panic!("not a failure")
            };
            let parts: Vec<&str> = observed.split("; ").collect();
            assert_eq!(parts.len(), 5, "{observed}");
            assert_eq!(parts[0], "reference: the time server time.example");
            assert!(
                parts[1].starts_with("this host: its clock reads 20")
                    && parts[1].contains(" UTC, 1 h 0 min behind the reference (20"),
                "{}",
                parts[1]
            );
            assert!(parts[4].starts_with("sc3: its clock reads"), "{}", parts[4]);
            assert!(!fix.contains("this host's own clock first"), "{fix}");

            for (answer, why) in [
                (
                    "offset=0.1\nstratum=16\nleap=3",
                    "it is not synchronised (stratum 16, leap indicator 3)",
                ),
                (
                    "error=no answer to two tries of 3 seconds",
                    "no answer to two tries of 3 seconds",
                ),
            ] {
                let err = run(answer).unwrap_err().to_string();
                assert_eq!(
                    err,
                    format!("could not read the time reference time.example from this host: {why}")
                );
            }
        });
        let err = reference_offset(&Runner::default(), &Target::Local, "time example; id", 123)
            .unwrap_err();
        assert_eq!(err, "it is not a host name or an address");
    }

    /// The real program, run on this host against a time server on localhost that is a set
    /// amount ahead: the offset it prints is that amount.
    #[test]
    fn the_time_server_program_reads_a_real_exchange() {
        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_err()
        {
            eprintln!("python3 is not installed here: the program was not run");
            return;
        }
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = socket.local_addr().unwrap().port();
        let ahead = 90.0;
        std::thread::spawn(move || {
            let mut request = [0u8; 48];
            if let Ok((_, from)) = socket.recv_from(&mut request) {
                let stamp = ((now() + ahead + 2_208_988_800.0) * 4_294_967_296.0) as u64;
                let mut reply = [0u8; 48];
                reply[0] = 0x24; // no leap warning, version 4, a server
                reply[1] = 2; // stratum
                reply[32..40].copy_from_slice(&stamp.to_be_bytes());
                reply[40..48].copy_from_slice(&stamp.to_be_bytes());
                socket.send_to(&reply, from).ok();
            }
        });
        let offset =
            reference_offset(&Runner::default(), &Target::Local, "127.0.0.1", port).unwrap();
        assert!((offset - ahead).abs() < 2.0, "{offset}");
    }
}
