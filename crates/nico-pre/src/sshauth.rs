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

//! Passwords for the hosts that accept only a password.
//!
//! The runner first connects without waiting on a person (`BatchMode`). When that fails because
//! the host wants a password, the runner asks [`Credentials`] for one and connects once more with
//! it. The password comes from, in this order: what this run already has for the host, the
//! variable [`variable_for`] names for the host, or a prompt on the terminal. Nothing is stored on
//! disk and no password is kept past the run.
//!
//! `ssh` is given the password through `SSH_ASKPASS`: the helper is this same binary, started by
//! `ssh`, and it answers only a prompt that asks for a password (see [`askpass`]). The password
//! travels in the environment of that one `ssh`, never in an argument, so it is not in the process
//! list; the same user, and root, can read the environment of a process while it runs.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::sync::{Arc, Mutex};

use crate::secrets::Secret;

/// The start of the name of the variable that holds the password of one host.
pub(crate) const VARIABLE_PREFIX: &str = "NICO_PRE_SSH_PASSWORD_";

/// The variable that carries a password to the helper `ssh` starts. Only the runner sets it, on
/// the one `ssh` that needs it; a nico-pre that finds it set is that helper.
pub(crate) const HELPER_VALUE: &str = "NICO_PRE_ASKPASS_VALUE";

/// The name of the variable that holds the password of `destination`: the prefix, then the
/// destination as it is given to `ssh`, upper-cased, with every character that is not a letter or
/// a digit replaced by `_` (a shell cannot export a name with a dot, or one that starts with a
/// digit, and the prefix keeps it from starting with one).
pub(crate) fn variable_for(destination: &str) -> String {
    let host: String = destination
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    format!("{VARIABLE_PREFIX}{host}")
}

/// Whether the message of a failed `ssh` says the host wants a password: its list of the methods
/// that can still succeed has `password` or `keyboard-interactive` in it, as in
/// `h: Permission denied (publickey,password).`
pub(crate) fn needs_password(stderr: &str) -> bool {
    stderr.lines().any(|line| {
        let Some((_, rest)) = line.split_once("Permission denied (") else {
            return false;
        };
        let Some((methods, _)) = rest.split_once(')') else {
            return false;
        };
        methods
            .split(',')
            .any(|m| matches!(m.trim(), "password" | "keyboard-interactive"))
    })
}

/// What the helper answers to the prompt `ssh` passes it: the password to a prompt that asks for
/// one, nothing to any other (a key's passphrase, a host key to accept, a one-time code), which
/// `ssh` then takes as no answer.
pub(crate) fn askpass_answer<'a>(prompt: &str, password: &'a str) -> Option<&'a str> {
    prompt
        .to_ascii_lowercase()
        .contains("password")
        .then_some(password)
}

/// The helper `ssh` starts: prints the answer to its prompt, or fails when it has none.
pub(crate) fn askpass(prompt: Option<&OsStr>, password: &OsStr) -> std::process::ExitCode {
    use std::io::Write as _;

    let prompt = prompt.map(|p| p.to_string_lossy().into_owned());
    let password = password.to_string_lossy();
    let Some(answer) = askpass_answer(prompt.as_deref().unwrap_or(""), &password) else {
        return std::process::ExitCode::FAILURE;
    };
    match writeln!(std::io::stdout(), "{answer}") {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(_) => std::process::ExitCode::FAILURE,
    }
}

/// The names, among `names`, of the variables the runner keeps from every program it starts: the
/// passwords the operator set for hosts, and the helper's value. The one `ssh` that needs a
/// password is given the helper's value afterwards.
pub(crate) fn withheld(names: impl IntoIterator<Item = OsString>) -> Vec<OsString> {
    names
        .into_iter()
        .filter(|name| {
            let name = name.to_string_lossy();
            name.starts_with(VARIABLE_PREFIX) || name == HELPER_VALUE
        })
        .collect()
}

/// Where a password comes from, apart from what the run already has.
pub(crate) trait Source: Send + Sync {
    /// The value of the environment variable `name`, when it is set and not empty.
    fn variable(&self, name: &str) -> Option<String>;
    /// What the person typed at `question`, with what they typed hidden; `None` when there is no
    /// terminal to ask on. An empty answer is the person taking the offer in `question`.
    fn ask(&self, question: &str) -> Option<String>;
}

/// The environment and the terminal of this process.
#[cfg_attr(test, allow(dead_code, reason = "tests script the source"))]
struct Terminal;

impl Source for Terminal {
    fn variable(&self, name: &str) -> Option<String> {
        std::env::var(name).ok().filter(|value| !value.is_empty())
    }

    fn ask(&self, question: &str) -> Option<String> {
        read_hidden(question)
    }
}

/// Asks on the controlling terminal, not on stdin or stdout, which a run may have redirected (the
/// JSON report is on stdout). The echo is turned off with `stty` for the answer and restored
/// after; where it cannot be turned off, nothing is asked.
#[cfg(unix)]
#[cfg_attr(test, allow(dead_code, reason = "tests script the source"))]
fn read_hidden(question: &str) -> Option<String> {
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::process::{Command, Stdio};

    let tty = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .ok()?;
    let mut out = tty.try_clone().ok()?;
    let stty = |args: &[&str]| -> Option<String> {
        let output = Command::new("stty")
            .args(args)
            .stdin(Stdio::from(tty.try_clone().ok()?))
            .stderr(Stdio::null())
            .output()
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
    };
    let saved = stty(&["-g"])?;
    stty(&["-echo"])?;
    let mut line = String::new();
    let read = write!(out, "{question}")
        .and_then(|()| out.flush())
        .and_then(|()| BufReader::new(&tty).read_line(&mut line));
    let _ = stty(&[saved.as_str()]);
    let _ = writeln!(out);
    read.ok()?;
    Some(line.trim_end_matches(['\r', '\n']).to_string())
}

#[cfg(not(unix))]
#[cfg_attr(test, allow(dead_code, reason = "tests script the source"))]
fn read_hidden(_question: &str) -> Option<String> {
    None
}

/// The passwords this run has, and where it gets the next one.
pub(crate) struct Credentials {
    source: Arc<dyn Source>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// The password that worked, or is being tried, for a destination.
    by_destination: HashMap<String, Arc<Secret>>,
    /// The password typed for a user, and the destination it was typed for, to offer for the
    /// next host that user logs in to.
    by_user: HashMap<String, (String, Arc<Secret>)>,
}

impl Default for Credentials {
    fn default() -> Self {
        // A test that meets a host that wants a password must not stop to ask the developer.
        #[cfg(test)]
        return Self::new(Arc::new(Unattended));
        #[cfg(not(test))]
        Self::new(Arc::new(Terminal))
    }
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Credentials(<redacted>)")
    }
}

impl Credentials {
    pub(crate) fn new(source: Arc<dyn Source>) -> Self {
        Self {
            source,
            state: Mutex::default(),
        }
    }

    /// The password this run already has for `destination`.
    pub(crate) fn cached(&self, destination: &str) -> Option<Arc<Secret>> {
        self.lock().by_destination.get(destination).cloned()
    }

    /// A password for `destination`: the one in its variable, else what the person types, which
    /// may be the offer to use the one typed for another host of the same user. `user` is asked
    /// for only when there is something to offer. The prompts are one at a time.
    pub(crate) fn obtain(
        &self,
        destination: &str,
        user: impl FnOnce() -> Option<String>,
    ) -> Option<Arc<Secret>> {
        let mut state = self.lock();
        if let Some(value) = self.source.variable(&variable_for(destination)) {
            let secret = Arc::new(Secret::new(value));
            state
                .by_destination
                .insert(destination.to_string(), Arc::clone(&secret));
            return Some(secret);
        }
        let user = user();
        let offer = user
            .as_deref()
            .and_then(|user| state.by_user.get(user).cloned());
        let question = match &offer {
            Some((typed_for, _)) => {
                format!("Password for {destination} (Enter = the one typed for {typed_for}): ")
            }
            None => format!("Password for {destination}: "),
        };
        let typed = self.source.ask(&question)?;
        let secret = if typed.is_empty() {
            offer?.1
        } else {
            Arc::new(Secret::new(typed))
        };
        state
            .by_destination
            .insert(destination.to_string(), Arc::clone(&secret));
        if let Some(user) = user {
            state
                .by_user
                .entry(user)
                .or_insert_with(|| (destination.to_string(), Arc::clone(&secret)));
        }
        Some(secret)
    }

    /// Drops the password of `destination`: the host did not accept it, so it is neither used
    /// again nor offered for another host.
    pub(crate) fn forget(&self, destination: &str) {
        let mut state = self.lock();
        if let Some(secret) = state.by_destination.remove(destination) {
            state
                .by_user
                .retain(|_, (_, offered)| !Arc::ptr_eq(offered, &secret));
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        // A panic while a password was being typed leaves nothing half-written worth refusing.
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// A source that has nothing: no variable and no terminal.
#[cfg(test)]
struct Unattended;

#[cfg(test)]
impl Source for Unattended {
    fn variable(&self, _name: &str) -> Option<String> {
        None
    }

    fn ask(&self, _question: &str) -> Option<String> {
        None
    }
}

/// A source a test scripts: some variables, and the answers to the prompts in order. It records
/// each question.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct Scripted {
    variables: HashMap<String, String>,
    answers: Mutex<std::collections::VecDeque<String>>,
    asked: Mutex<Vec<String>>,
}

#[cfg(test)]
impl Scripted {
    pub(crate) fn new(variables: &[(&str, &str)], answers: &[&str]) -> Arc<Self> {
        Arc::new(Self {
            variables: variables
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect(),
            answers: Mutex::new(answers.iter().map(|a| (*a).to_string()).collect()),
            asked: Mutex::default(),
        })
    }

    /// The questions put to the person, in order.
    pub(crate) fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }
}

#[cfg(test)]
impl Source for Scripted {
    fn variable(&self, name: &str) -> Option<String> {
        self.variables.get(name).cloned()
    }

    fn ask(&self, question: &str) -> Option<String> {
        self.asked.lock().unwrap().push(question.to_string());
        self.answers.lock().unwrap().pop_front()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The variable of a host: the host as `ssh` gets it, upper-cased, anything that is not a
    /// letter or digit a `_`, behind the prefix.
    #[test]
    fn a_host_has_one_variable_a_shell_can_export() {
        let cases = [
            ("control22", "NICO_PRE_SSH_PASSWORD_CONTROL22"),
            ("7.243.86.129", "NICO_PRE_SSH_PASSWORD_7_243_86_129"),
            (
                "bmc-a.site1.example",
                "NICO_PRE_SSH_PASSWORD_BMC_A_SITE1_EXAMPLE",
            ),
            (
                "nicouser@7.243.86.129",
                "NICO_PRE_SSH_PASSWORD_NICOUSER_7_243_86_129",
            ),
            ("é1", "NICO_PRE_SSH_PASSWORD__1"),
        ];
        for (host, variable) in cases {
            assert_eq!(variable_for(host), variable, "{host}");
            assert!(
                variable
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'),
                "{variable}"
            );
        }
    }

    /// Only the message that lists `password` or `keyboard-interactive` among the methods left
    /// is a host that wants a password; a host key, a refused connection, or a key-only host is
    /// not.
    #[test]
    fn only_a_host_that_lists_a_password_method_wants_one() {
        let cases = [
            ("h: Permission denied (publickey,password).", true),
            ("u@h: Permission denied (password).", true),
            (
                "h: Permission denied (publickey,keyboard-interactive).",
                true,
            ),
            (
                "h: Permission denied (publickey,gssapi-keyex,gssapi-with-mic,password).",
                true,
            ),
            (
                "warning\nh: Permission denied (publickey,password).\n",
                true,
            ),
            ("h: Permission denied (publickey).", false),
            ("Permission denied, please try again.", false),
            ("Host key verification failed.", false),
            ("ssh: connect to host h port 22: Connection refused", false),
            (
                "h: Permission denied (publickey,passwordless-thing).",
                false,
            ),
            ("", false),
        ];
        for (stderr, wants) in cases {
            assert_eq!(needs_password(stderr), wants, "{stderr:?}");
        }
    }

    /// The helper gives the password to a prompt that asks for one and to nothing else: not a
    /// passphrase, a host key, or a code.
    #[test]
    fn the_helper_answers_only_a_password_prompt() {
        let cases = [
            ("nicouser@control22's password: ", true),
            ("Password: ", true),
            ("(nicouser@control22) Password: ", true),
            (
                "Enter passphrase for key '/home/u/.ssh/id_ed25519': ",
                false,
            ),
            (
                "The authenticity of host 'h' can't be established.\nAre you sure you want to continue connecting (yes/no)? ",
                false,
            ),
            ("Verification code: ", false),
            ("", false),
        ];
        for (prompt, answered) in cases {
            assert_eq!(
                askpass_answer(prompt, "hunter2"),
                answered.then_some("hunter2"),
                "{prompt:?}"
            );
        }
    }

    /// The variables kept from every child: a host's password and the helper's value, nothing
    /// else, the user's own `SSH_ASKPASS` included.
    #[test]
    fn the_runner_withholds_the_password_variables_and_no_others() {
        let names = [
            "PATH",
            "SSH_ASKPASS",
            "SSH_ASKPASS_REQUIRE",
            "NICO_PRE_SSH_PASSWORD_CONTROL22",
            "NICO_PRE_SSH_PASSWORD_7_243_86_129",
            "NICO_PRE_ASKPASS_VALUE",
            "NICO_PRE_NTP_PORT",
        ]
        .map(OsString::from);
        let kept = withheld(names);
        assert_eq!(
            kept,
            [
                "NICO_PRE_SSH_PASSWORD_CONTROL22",
                "NICO_PRE_SSH_PASSWORD_7_243_86_129",
                "NICO_PRE_ASKPASS_VALUE"
            ]
            .map(OsString::from)
        );
    }

    /// A password typed for one host of a user is offered for the next host of that user, and
    /// the empty answer takes the offer; another user gets no offer, and a password a host
    /// refused is neither used again for it nor offered to another.
    #[test]
    fn a_typed_password_is_offered_to_the_next_host_of_the_same_user() {
        let source = Scripted::new(&[], &["pw-one", "", "pw-other", ""]);
        let credentials = Credentials::new(source.clone());
        let user = |name: &'static str| move || Some(name.to_string());

        let first = credentials.obtain("a@h1", user("a")).unwrap();
        assert_eq!(first.expose(), "pw-one");
        let second = credentials.obtain("a@h2", user("a")).unwrap();
        assert_eq!(
            second.expose(),
            "pw-one",
            "the empty answer takes the offer"
        );
        let other = credentials.obtain("b@h3", user("b")).unwrap();
        assert_eq!(other.expose(), "pw-other");

        let asked = source.asked();
        assert_eq!(asked[0], "Password for a@h1: ");
        assert_eq!(
            asked[1],
            "Password for a@h2 (Enter = the one typed for a@h1): "
        );
        assert_eq!(asked[2], "Password for b@h3: ", "no offer across users");

        // Refused: not kept, not offered; and an empty answer with nothing to take is no
        // password.
        credentials.forget("a@h1");
        assert!(credentials.cached("a@h1").is_none());
        assert!(
            credentials.cached("a@h2").is_some(),
            "a host that took the password keeps it"
        );
        assert!(credentials.obtain("a@h4", user("a")).is_none());
        assert_eq!(source.asked().last().unwrap(), "Password for a@h4: ");
    }

    /// The variable beats the prompt, which is then not asked.
    #[test]
    fn the_variable_is_used_before_the_prompt() {
        let source = Scripted::new(
            &[("NICO_PRE_SSH_PASSWORD_CONTROL22", "from-env")],
            &["typed"],
        );
        let credentials = Credentials::new(source.clone());
        let got = credentials.obtain("control22", || None).unwrap();
        assert_eq!(got.expose(), "from-env");
        assert!(source.asked().is_empty());
        assert_eq!(
            credentials.cached("control22").unwrap().expose(),
            "from-env"
        );
    }

    /// No password is shown by a debug print.
    #[test]
    fn credentials_do_not_print() {
        let credentials = Credentials::new(Scripted::new(&[], &["s3cret-pw"]));
        credentials.obtain("h", || None).unwrap();
        assert!(!format!("{credentials:?}").contains("s3cret"));
    }
}
