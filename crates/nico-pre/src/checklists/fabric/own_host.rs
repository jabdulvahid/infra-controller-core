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

//! The host `nico-pre` runs on, as a destination of the MTU checks: a machine outside the
//! segments that a site controller reaches from the first day, since it is where the site
//! controller was asked from. Nothing in the site definition states its address: the site
//! controller's own SSH session names the address it sees the host at.

use std::net::IpAddr;

use crate::probe::{Runner, Target};

/// What the results call it.
pub(super) const NAME: &str = "the host nico-pre runs on";

/// The client address of the SSH session the command runs in.
const SESSION: &str = r#"echo "${SSH_CONNECTION%% *}""#;

/// The address `target` sees this host at: the client of the SSH session it is asked in.
/// `Ok(None)` when the session names none this tool can read. `Err` is why `target` could not
/// be asked.
pub(super) fn seen_from(runner: &Runner, target: &Target) -> Result<Option<IpAddr>, String> {
    let out = runner
        .run(target, &["sh", "-c", SESSION], None)
        .map_err(|e| e.to_string())?;
    Ok(out
        .stdout_text()
        .split_whitespace()
        .next()
        .and_then(|word| word.parse().ok()))
}

/// The MTU of the interface of this host, `own`, that holds `address`. `None` when no interface
/// holds it (the session was translated on the way, or came through another host), or when the
/// host could not say.
pub(super) fn mtu(runner: &Runner, own: &Target, address: IpAddr) -> Option<u32> {
    let script = format!(
        r#"dev=$(ip -o addr show to {address} 2>/dev/null | awk '{{print $2; exit}}'); [ -n "$dev" ] && cat "/sys/class/net/$dev/mtu""#
    );
    let out = runner.run(own, &["sh", "-c", &script], None).ok()?;
    out.stdout_text().trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe;

    /// The session's client address is read, with or without the rest of `SSH_CONNECTION`; a
    /// session that names none, or an address with a zone, gives none. The MTU is the number the
    /// host prints, and none when it prints nothing.
    #[test]
    fn the_address_and_the_mtu_are_read() {
        let dir = tempfile::tempdir().unwrap();
        let runner = |printed: &str| {
            let path = dir.path().join("ssh");
            probe::write_script(
                &path,
                &format!("printf '%s\\n' '{printed}'; printf '\\n@nico-pre-exit=0@\\n' >&2"),
            );
            Runner::default().with_ssh_program(path)
        };
        let target = Target::Ssh("sc1".to_string());
        let cases = [
            ("10.10.0.5", Some("10.10.0.5")),
            ("fd00::5", Some("fd00::5")),
            ("", None),
            ("fe80::1%eth0", None),
        ];
        for (printed, want) in cases {
            assert_eq!(
                seen_from(&runner(printed), &target).unwrap(),
                want.map(|a| a.parse::<IpAddr>().unwrap()),
                "{printed:?}"
            );
        }
        let address: IpAddr = "10.10.0.5".parse().unwrap();
        assert_eq!(mtu(&runner("1500"), &target, address), Some(1500));
        assert_eq!(mtu(&runner(""), &target, address), None);
    }
}
