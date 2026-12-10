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

//! `fabric.pxe.fetch`: from the host-side probe hosts, the boot artifact a host chains from
//! `nico-pxe` downloads completely from the PXE VIP.
//!
//! The artifact is `x86_64/scout.efi`, which the iPXE script of every host fetches from
//! `<VIP>/public/blobs/internal/`. A large transfer shows faults a ping does not: a TCP MSS or
//! VXLAN MTU that is too big stalls or resets it, and a reply that leaves by another path
//! (`fabric.vip.return-path`) never completes the handshake. Two `curl` runs on each probe host:
//! a `HEAD` for the status and `Content-Length`, then the download to nowhere, with the bytes
//! received and the time. The failure names the stage it reached.

use std::net::IpAddr;
use std::time::Duration;

use eyre::eyre;

use crate::harness::{Ctx, Outcome};
use crate::probe::{self, Runner, Target};
use crate::sitedef::SiteDef;

/// The path of the artifact on the VIP.
const ARTIFACT: &str = "/public/blobs/internal/x86_64/scout.efi";

/// Seconds `curl` waits to connect, and at most for the whole download.
const CONNECT: &str = "5";
const TRANSFER: &str = "600";
/// How long the runner lets one probe host take: the transfer, the `HEAD` and some margin.
const RUNNER_TIMEOUT: Duration = Duration::from_secs(660);

pub(super) fn run(ctx: &Ctx) -> eyre::Result<Outcome> {
    check(ctx.sd, &probe::shared().with_timeout(RUNNER_TIMEOUT))
}

fn url(vip: IpAddr) -> String {
    match vip {
        IpAddr::V4(_) => format!("http://{vip}{ARTIFACT}"),
        IpAddr::V6(_) => format!("http://[{vip}]{ARTIFACT}"),
    }
}

/// The script a probe host runs: the `HEAD`, then the download, each under a `@@` line, each with
/// the exit status of `curl` after it.
fn script(url: &str) -> String {
    format!(
        "echo '@@head'; curl -sS -I --connect-timeout {CONNECT} --max-time 15 '{url}' 2>&1; echo \"status=$?\"\n\
         echo '@@get'; curl -sS -o /dev/null -w 'code=%{{http_code}} size=%{{size_download}} time=%{{time_total}}\\n' \
         --connect-timeout {CONNECT} --max-time {TRANSFER} --speed-time 20 --speed-limit 1024 '{url}' 2>&1; echo \"status=$?\"\n"
    )
}

/// What the `HEAD` said.
#[derive(Debug, Default, Clone, PartialEq)]
struct Head {
    /// The exit status of `curl`.
    status: i32,
    http: Option<u16>,
    length: Option<u64>,
    /// `curl`'s own message, when it printed one.
    message: Option<String>,
}

/// What the download said.
#[derive(Debug, Default, Clone, PartialEq)]
struct Get {
    status: i32,
    code: Option<u16>,
    size: Option<u64>,
    secs: Option<f64>,
    message: Option<String>,
}

pub(super) fn exit_status(text: &str) -> i32 {
    text.lines()
        .rev()
        .find_map(|l| l.strip_prefix("status="))
        .and_then(|n| n.trim().parse().ok())
        .unwrap_or(-1)
}

pub(super) fn curl_message(text: &str) -> Option<String> {
    text.lines()
        .find(|l| l.starts_with("curl:"))
        .map(|l| l.trim_start_matches("curl:").trim().to_string())
}

fn parse_head(text: &str) -> Head {
    let http = text
        .lines()
        .find(|l| l.starts_with("HTTP/"))
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok());
    let length = text.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.eq_ignore_ascii_case("content-length")
            .then(|| v.trim().parse().ok())?
    });
    Head {
        status: exit_status(text),
        http,
        length,
        message: curl_message(text),
    }
}

fn parse_get(text: &str) -> Get {
    let field = |name: &str| {
        text.lines().find_map(|l| {
            l.split_whitespace()
                .find_map(|w| w.strip_prefix(name))
                .map(str::to_string)
        })
    };
    Get {
        status: exit_status(text),
        code: field("code=").and_then(|c| c.parse().ok()),
        size: field("size=").and_then(|c| c.parse().ok()),
        secs: field("time=").and_then(|c| c.parse().ok()),
        message: curl_message(text),
    }
}

/// The two sections of a probe host's output.
fn sections(text: &str) -> (Head, Get) {
    let mut head = String::new();
    let mut get = String::new();
    let mut into: Option<&mut String> = None;
    for line in text.lines() {
        match line {
            "@@head" => into = Some(&mut head),
            "@@get" => into = Some(&mut get),
            _ => {
                if let Some(s) = into.as_deref_mut() {
                    s.push_str(line);
                    s.push('\n');
                }
            }
        }
    }
    (parse_head(&head), parse_get(&get))
}

/// How far a failure got.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Stage {
    Connect,
    Headers,
    Body,
}

impl Stage {
    fn name(self) -> &'static str {
        match self {
            Stage::Connect => "connect",
            Stage::Headers => "headers",
            Stage::Body => "body",
        }
    }
}

#[derive(Debug, PartialEq)]
enum Verdict {
    Ok { bytes: u64, secs: f64 },
    Fail { stage: Stage, why: String },
}

pub(super) fn curl_reason(status: i32) -> String {
    match status {
        6 => "the name did not resolve".to_string(),
        7 => "connection refused or the host is unreachable".to_string(),
        18 => "the connection closed before the whole file arrived".to_string(),
        28 => "timed out".to_string(),
        35 => "the TLS handshake failed".to_string(),
        52 => "the server sent an empty reply".to_string(),
        56 => "the connection was reset".to_string(),
        n => format!("curl exit {n}"),
    }
}

fn judge(head: &Head, get: &Get) -> Verdict {
    let fail = |stage, why: String| Verdict::Fail { stage, why };
    if head.status != 0 {
        // Nothing answered (no name, refused or unreachable, timed out) is the connect stage; a
        // reset or an empty reply (52, 56) came from something that answered.
        let stage = if matches!(head.status, 6 | 7 | 28) {
            Stage::Connect
        } else {
            Stage::Headers
        };
        return fail(
            stage,
            format!(
                "{}{}",
                curl_reason(head.status),
                head.message
                    .as_deref()
                    .map_or(String::new(), |m| format!(" ({m})"))
            ),
        );
    }
    match head.http {
        Some(code) if (200..300).contains(&code) => {}
        Some(code) => return fail(Stage::Headers, format!("HTTP {code} on HEAD")),
        None => return fail(Stage::Headers, "no HTTP status in the reply".to_string()),
    }
    let Some(length) = head.length else {
        return fail(
            Stage::Headers,
            "no Content-Length to compare the download with".to_string(),
        );
    };
    let received = get.size.unwrap_or(0);
    if get.status != 0 {
        return fail(
            Stage::Body,
            format!(
                "{received} of {length} bytes received; {}",
                curl_reason(get.status)
            ),
        );
    }
    match get.code {
        Some(code) if (200..300).contains(&code) => {}
        Some(code) => return fail(Stage::Headers, format!("HTTP {code} on GET")),
        None => return fail(Stage::Headers, "no HTTP status on GET".to_string()),
    }
    if received != length {
        return fail(
            Stage::Body,
            format!("{received} of {length} bytes received"),
        );
    }
    Verdict::Ok {
        bytes: received,
        secs: get.secs.unwrap_or(0.0),
    }
}

struct Vantage {
    name: String,
    target: Target,
}

/// The host-side probe hosts: the admin one and one per hostInband segment.
fn vantages(sd: &SiteDef) -> Vec<Vantage> {
    let Some(p) = sd.hosts.probe_hosts.as_ref() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(a) = p.admin {
        out.push(Vantage {
            name: format!("probeHosts.admin {a}"),
            target: Target::Ssh(a.to_string()),
        });
    }
    out.extend(p.host_inband.iter().map(|h| Vantage {
        name: format!("probeHosts.hostInband[{}] {}", h.name, h.address),
        target: Target::Ssh(h.address.to_string()),
    }));
    out
}

fn check(sd: &SiteDef, runner: &Runner) -> eyre::Result<Outcome> {
    let vantages = vantages(sd);
    if vantages.is_empty() {
        return Ok(Outcome::Skip("no hosts.probeHosts stated".to_string()));
    }
    let vip = sd.network.service_vips.pxe;
    let script = script(&url(vip));
    let mut fails: Vec<(Stage, String)> = Vec::new();
    let mut unreached = Vec::new();
    let mut ok = Vec::new();
    for v in &vantages {
        let out = match runner.run(&v.target, &["sh", "-c", &script], None) {
            Ok(out) => out,
            Err(e) => {
                unreached.push(format!("{}: {e}", v.name));
                continue;
            }
        };
        if out.status == 127 {
            unreached.push(format!("{}: `sh` or `curl` is not installed there", v.name));
            continue;
        }
        let (head, get) = sections(&out.stdout_text());
        if head.status == 127 || get.status == 127 {
            unreached.push(format!("{}: `curl` is not installed there", v.name));
            continue;
        }
        match judge(&head, &get) {
            Verdict::Ok { bytes, secs } => ok.push((v.name.clone(), bytes, secs)),
            Verdict::Fail { stage, why } => {
                fails.push((stage, format!("{} at {}: {why}", stage.name(), v.name)));
            }
        }
    }
    if !unreached.is_empty() && fails.is_empty() {
        return Err(eyre!("could not fetch from {}", unreached.join("; ")));
    }
    if !fails.is_empty() {
        let lines: Vec<String> = fails.iter().map(|(_, l)| l.clone()).collect();
        // Nothing answered from anywhere: not deployed yet, or the path is broken; not a verdict
        // on the transfer.
        if ok.is_empty() && fails.iter().all(|(s, _)| *s == Stage::Connect) {
            return Ok(Outcome::Warn {
                observed: format!(
                    "nico-pxe does not answer at {vip} from any probe host: {}",
                    lines.join("; ")
                ),
                fix: "deploy nico-pxe and run this again; if it is deployed, the reply path of \
                      the VIP is the first suspect (`fabric.vip.return-path`)"
                    .to_string(),
            });
        }
        return Ok(Outcome::Fail {
            observed: lines.join("; "),
            fix: "the return path of the VIP (`fabric.vip.return-path`), the path MTU or MSS, or \
                  the announcement of the VIP"
                .to_string(),
        });
    }
    let (_, bytes, _) = ok[0];
    let slowest = ok
        .iter()
        .map(|(_, b, s)| {
            if *s > 0.0 {
                *b as f64 / *s / 1_000_000.0
            } else {
                f64::INFINITY
            }
        })
        .fold(f64::INFINITY, f64::min);
    let rate = if slowest.is_finite() {
        format!(", slowest {slowest:.1} MB/s")
    } else {
        String::new()
    };
    Ok(Outcome::Pass(format!(
        "{} probe hosts fetched scout.efi from {vip} ({bytes} bytes): sizes match{rate}",
        ok.len()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::Example;

    /// What `curl` 8.14 printed against a local HTTP server (captured in a container): a full
    /// file, a 404, a response that stops after 40000 of 100000 bytes, and a refused connection.
    const REAL: &str = include_str!("fixtures/curl-pxe-linux.txt");

    fn real(section: &str) -> String {
        REAL.split("== ")
            .find(|s| s.starts_with(section))
            .and_then(|b| b.split_once('\n'))
            .map(|(_, rest)| rest.to_string())
            .unwrap_or_else(|| panic!("no `{section}` in the fixture"))
    }

    fn pair(name: &str) -> (Head, Get) {
        (
            parse_head(&real(&format!("head {name}"))),
            parse_get(&real(&format!("get {name}"))),
        )
    }

    /// `curl` output as the check reads it, and how each real transfer is judged.
    #[test]
    fn real_curl_output_is_read_and_judged() {
        let (head, get) = pair("ok");
        assert_eq!(
            (head.http, head.length, head.status),
            (Some(200), Some(100000), 0)
        );
        assert_eq!(
            (get.code, get.size, get.status),
            (Some(200), Some(100000), 0)
        );
        assert!(matches!(
            judge(&head, &get),
            Verdict::Ok { bytes: 100000, .. }
        ));

        let (head, get) = pair("404");
        assert_eq!(head.http, Some(404));
        assert_eq!(
            judge(&head, &get),
            Verdict::Fail {
                stage: Stage::Headers,
                why: "HTTP 404 on HEAD".to_string()
            }
        );

        let (head, get) = pair("cut");
        assert_eq!((get.status, get.size), (18, Some(40000)));
        assert_eq!(
            judge(&head, &get),
            Verdict::Fail {
                stage: Stage::Body,
                why: "40000 of 100000 bytes received; the connection closed before the whole file arrived".to_string()
            }
        );

        let (head, get) = pair("refused");
        assert_eq!(head.status, 7);
        let Verdict::Fail { stage, why } = judge(&head, &get) else {
            panic!()
        };
        assert_eq!(stage, Stage::Connect);
        assert!(
            why.contains("connection refused")
                && why.contains("Failed to connect to 127.0.0.1 port 8099"),
            "{why}"
        );
    }

    fn head(http: Option<u16>, length: Option<u64>) -> Head {
        Head {
            status: 0,
            http,
            length,
            message: None,
        }
    }

    fn get(status: i32, code: Option<u16>, size: u64) -> Get {
        Get {
            status,
            code,
            size: Some(size),
            secs: Some(1.0),
            message: None,
        }
    }

    /// The forms the captures do not include: a timeout, a reset, a stalled transfer, an HTTP
    /// error only on the download, a body that ends short with no error, and no length.
    #[test]
    fn the_other_ways_a_fetch_can_go_wrong() {
        let timeout = Head {
            status: 28,
            message: Some("Connection timed out after 5001 milliseconds".to_string()),
            ..Head::default()
        };
        let Verdict::Fail { stage, why } = judge(&timeout, &Get::default()) else {
            panic!()
        };
        assert_eq!(stage, Stage::Connect);
        assert!(
            why.starts_with("timed out") && why.contains("5001"),
            "{why}"
        );

        let ok_head = head(Some(200), Some(1000));
        let cases = [
            (
                "a reset",
                get(56, Some(200), 300),
                Stage::Body,
                "300 of 1000 bytes received; the connection was reset",
            ),
            (
                "a stall",
                get(28, Some(200), 10),
                Stage::Body,
                "10 of 1000 bytes received; timed out",
            ),
            (
                "an empty reply",
                get(52, None, 0),
                Stage::Body,
                "0 of 1000 bytes received; the server sent an empty reply",
            ),
            (
                "an error on the download only",
                get(0, Some(503), 0),
                Stage::Headers,
                "HTTP 503 on GET",
            ),
            (
                "a short body without an error",
                get(0, Some(200), 999),
                Stage::Body,
                "999 of 1000 bytes received",
            ),
        ];
        for (name, g, want_stage, said) in cases {
            let Verdict::Fail { stage, why } = judge(&ok_head, &g) else {
                panic!("{name}")
            };
            assert_eq!(stage, want_stage, "{name}");
            assert_eq!(why, said, "{name}");
        }
        let Verdict::Fail { why, .. } = judge(&head(Some(200), None), &get(0, Some(200), 5)) else {
            panic!()
        };
        assert!(why.contains("no Content-Length"), "{why}");
        let Verdict::Fail { why, .. } = judge(&head(None, None), &get(0, None, 0)) else {
            panic!()
        };
        assert!(why.contains("no HTTP status"), "{why}");
    }

    /// A `HEAD` that something answered and then reset, or answered with nothing, is a failure at
    /// the headers stage; only silence (no name, refused, timed out) is the connect stage that
    /// can mean the service is not deployed yet.
    #[test]
    fn a_reset_head_is_not_a_silent_vip() {
        for (status, stage) in [
            (6, Stage::Connect),
            (7, Stage::Connect),
            (28, Stage::Connect),
            (52, Stage::Headers),
            (56, Stage::Headers),
        ] {
            let head = Head {
                status,
                ..Head::default()
            };
            let Verdict::Fail { stage: got, .. } = judge(&head, &Get::default()) else {
                panic!("exit {status}")
            };
            assert_eq!(got, stage, "curl exit {status}");
        }
    }

    /// The script asks the VIP for the artifact twice, with the timeouts that stop a stalled
    /// transfer, and brackets an IPv6 VIP.
    #[test]
    fn the_script_fetches_the_artifact_from_the_vip() {
        let s = script(&url("10.10.126.197".parse().unwrap()));
        assert!(s.contains("curl -sS -I --connect-timeout 5 --max-time 15 'http://10.10.126.197/public/blobs/internal/x86_64/scout.efi'"), "{s}");
        assert!(s.contains("--max-time 600 --speed-time 20 --speed-limit 1024 'http://10.10.126.197/public/blobs/internal/x86_64/scout.efi'"), "{s}");
        assert_eq!(
            url("fd00::5".parse().unwrap()),
            "http://[fd00::5]/public/blobs/internal/x86_64/scout.efi"
        );
    }

    /// Fake `ssh` that is a probe host whose `curl` gives `output` (the two sections), reporting
    /// success the way the remote shell does.
    fn probe_host(dir: &std::path::Path, output: &str) -> Runner {
        let path = dir.join("ssh");
        let body =
            format!("cat <<'NICO_EOF'\n{output}\nNICO_EOF\nprintf '\\n@nico-pre-exit=0@\\n' >&2");
        probe::write_script(&path, &body);
        Runner::default().with_ssh_program(path)
    }

    fn sections_text(name: &str) -> String {
        format!(
            "@@head\n{}\n@@get\n{}\n",
            real(&format!("head {name}")),
            real(&format!("get {name}"))
        )
    }

    /// The whole check over the example (an admin and a hostInband probe host): a full fetch
    /// passes; a cut transfer fails naming the stage, the probe host and the bytes; nothing
    /// answering anywhere is a warning, not a failure; and no probe host is a skip.
    #[test]
    fn the_check_fetches_from_each_probe_host() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let outcome = check(ctx.sd, &probe_host(dir.path(), &sections_text("ok"))).unwrap();
            let Outcome::Pass(text) = &outcome else { panic!("{outcome:?}") };
            assert!(text.starts_with("2 probe hosts fetched scout.efi from 10.10.126.197 (100000 bytes): sizes match"), "{text}");
            let outcome = probe::with_test_runner(probe_host(dir.path(), &sections_text("ok")), || run(ctx).unwrap());
            assert!(matches!(outcome, Outcome::Pass(_)), "{outcome:?}");

            let outcome = check(ctx.sd, &probe_host(dir.path(), &sections_text("cut"))).unwrap();
            let Outcome::Fail { observed, .. } = &outcome else { panic!("{outcome:?}") };
            assert!(observed.contains("body at probeHosts.admin 10.10.60.250: 40000 of 100000 bytes received"), "{observed}");
            assert!(observed.contains("probeHosts.hostInband[rack1] 10.10.72.250"), "{observed}");

            let outcome = check(ctx.sd, &probe_host(dir.path(), &sections_text("404"))).unwrap();
            assert!(matches!(&outcome, Outcome::Fail { observed, .. } if observed.contains("headers at probeHosts.admin")), "{outcome:?}");

            let outcome = check(ctx.sd, &probe_host(dir.path(), &sections_text("refused"))).unwrap();
            let Outcome::Warn { observed, .. } = &outcome else { panic!("{outcome:?}") };
            assert!(observed.starts_with("nico-pxe does not answer at 10.10.126.197 from any probe host"), "{observed}");

            let missing = probe_host(dir.path(), "@@head\nsh: curl: not found\nstatus=127\n@@get\nsh: curl: not found\nstatus=127\n");
            let err = check(ctx.sd, &missing).unwrap_err().to_string();
            assert!(err.contains("`curl` is not installed there"), "{err}");
        });
        let example = Example::new();
        example.with_ctx(|ctx| {
            let mut text = std::fs::read_to_string(ctx.site_def_path).unwrap();
            let start = text.find("  probeHosts:").unwrap();
            let end = start + text[start..].find("  siteControllers:").unwrap();
            text.replace_range(start..end, "");
            let sd = crate::sitedef::parse(&text).unwrap();
            let outcome = check(&sd, &Runner::default()).unwrap();
            assert!(
                matches!(&outcome, Outcome::Skip(w) if w.contains("no hosts.probeHosts")),
                "{outcome:?}"
            );
        });
    }
}
