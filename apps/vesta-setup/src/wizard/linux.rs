//! Linux choices rendered with the same terminal controls as portable setup.
use super::{Answer, Terminal, choose, input, view, with_choices};
use crate::{
    engine::Result,
    ui::{Row, TaskStatus, Tone},
};
use serde::Deserialize;
use std::{
    net::{Ipv4Addr, TcpListener},
    path::{Component, Path, PathBuf},
    process::Command,
};
use vesta_control::machine::settings::{MACHINE_NAME_MAX_BYTES, machine_name};

pub(crate) fn name(text: &str) -> Result<String> {
    machine_name(text).ok_or_else(|| {
        format!("Enter a host name between 1 and {MACHINE_NAME_MAX_BYTES} UTF-8 bytes.")
    })
}

#[derive(Clone, Copy)]
pub(crate) enum Startup {
    Automatic,
    AtBoot,
    Manual,
}
impl Startup {
    pub(crate) fn option(self) -> Option<&'static str> {
        match self {
            Self::Automatic => None,
            Self::AtBoot => Some("--no-start"),
            Self::Manual => Some("--no-service"),
        }
    }
    fn description(self) -> &'static str {
        match self {
            Self::Automatic => "Start now and at boot",
            Self::AtBoot => "Start at next boot",
            Self::Manual => "Install without a system service",
        }
    }
}

pub(crate) struct Setup<'a> {
    pub root: String,
    pub port: String,
    pub import: Option<&'a str>,
    pub startup: Startup,
    pub name: Option<String>,
    pub local_only: bool,
}

enum Page {
    Welcome,
    Location,
    Checks,
    Startup,
    Review,
}

impl Setup<'_> {
    pub(crate) fn existing(&self) -> bool {
        Path::new(&self.root).join("host.toml").is_file()
    }

    pub(crate) fn confirm(&mut self, terminal: &mut Terminal, release: &str) -> Result<()> {
        let local_only_flag = self.local_only;
        let mut page = Page::Welcome;
        loop {
            page = match page {
                Page::Welcome => {
                    if self.existing() {
                        let screen = with_choices(
                            view(
                                1,
                                "Welcome back to Vesta",
                                "Review an update or choose another data directory.",
                            ),
                            &[("Continue", "", false)],
                            0,
                        );
                        match choose(terminal, screen, 0)? {
                            Answer::Next(_) => Page::Location,
                            Answer::Back => return Err("setup_cancelled".into()),
                        }
                    } else {
                        match input(
                            terminal,
                            1,
                            "Welcome to Vesta",
                            "Host name shown in Launcher (Ctrl+U clears)",
                            self.name.clone().unwrap_or_else(|| "Vesta Server".into()),
                            |text| name(text).map(drop),
                        )? {
                            Answer::Next(text) => {
                                self.name = Some(name(&text)?);
                                Page::Location
                            }
                            Answer::Back => return Err("setup_cancelled".into()),
                        }
                    }
                }
                Page::Location => match input(
                    terminal,
                    2,
                    "Where should Vesta live?",
                    "Dedicated data directory (Ctrl+U clears)",
                    self.root.clone(),
                    |text| data_root(text).map(drop),
                )? {
                    Answer::Next(text) => {
                        let was_existing = self.existing();
                        self.root = data_root(&text)?;
                        if was_existing && !self.existing() && self.name.is_none() {
                            Page::Welcome
                        } else {
                            Page::Checks
                        }
                    }
                    Answer::Back => Page::Welcome,
                },
                Page::Checks => match self.check_connection(terminal, local_only_flag)? {
                    Answer::Next(()) => Page::Startup,
                    Answer::Back => Page::Location,
                },
                Page::Startup => {
                    let systemd = Path::new("/run/systemd/system").is_dir();
                    let start = [Startup::Automatic, Startup::AtBoot, Startup::Manual];
                    let selected = if systemd { self.startup as usize } else { 2 };
                    let screen = with_choices(
                        view(
                            4,
                            "How should Vesta start?",
                            "Choose when this host should be available to Launcher.",
                        ),
                        &[
                            (
                                start[0].description(),
                                "Enable the systemd service and start it now.",
                                !systemd,
                            ),
                            (
                                start[1].description(),
                                "Enable the service and leave it stopped for now.",
                                !systemd,
                            ),
                            (
                                start[2].description(),
                                "Start Vesta yourself when needed.",
                                false,
                            ),
                        ],
                        selected,
                    );
                    match choose(terminal, screen, selected)? {
                        Answer::Next(index) => {
                            self.startup = start[index];
                            Page::Review
                        }
                        Answer::Back => Page::Checks,
                    }
                }
                Page::Review => match choose(terminal, self.review(release), 2)? {
                    Answer::Next(0) => {
                        if !self.existing() && !available_port(&self.port, self.local_only) {
                            page = Page::Checks;
                            continue;
                        }
                        let mut installing = view(
                            6,
                            "Installing Vesta Server",
                            "Applying the settings you reviewed.",
                        );
                        installing.hint.clear();
                        return terminal.show(&installing);
                    }
                    Answer::Next(1) | Answer::Back => Page::Startup,
                    _ => return Err("setup_cancelled".into()),
                },
            };
        }
    }

    fn check_connection(
        &mut self,
        terminal: &mut Terminal,
        local_only_flag: bool,
    ) -> Result<Answer<()>> {
        if self.existing() {
            let screen = with_choices(
                view(
                    3,
                    "Connection checks",
                    "The installed host keeps its current port and network settings.",
                ),
                &[("Continue", "", false)],
                0,
            );
            return Ok(match choose(terminal, screen, 0)? {
                Answer::Next(_) => Answer::Next(()),
                Answer::Back => Answer::Back,
            });
        }
        if !local_only_flag {
            let choice = with_choices(
                view(
                    3,
                    "Where will you use Launcher?",
                    "Choose who can reach this host.",
                ),
                &[
                    (
                        "On your local network",
                        "Enable LAN discovery and configure supported firewalls.",
                        false,
                    ),
                    ("On this computer only", "Listen on loopback.", false),
                ],
                usize::from(self.local_only),
            );
            self.local_only = match choose(terminal, choice, usize::from(self.local_only))? {
                Answer::Next(index) => index == 1,
                Answer::Back => return Ok(Answer::Back),
            };
        }

        loop {
            let available = available_port(&self.port, self.local_only);
            let mut checks = view(
                3,
                "Connection checks",
                "Check settings before the service starts.",
            );
            checks.rows.push(Row::Task {
                label: if available {
                    format!("TCP port {} is available", self.port)
                } else {
                    format!("TCP port {} cannot be opened", self.port)
                },
                status: if available {
                    TaskStatus::Done
                } else {
                    TaskStatus::Failed
                },
            });
            if !self.local_only {
                let addresses = lan_addresses();
                checks.rows.push(if addresses.is_empty() {
                    Row::Notice { tone: Tone::Warning, text: "No active LAN IPv4 address was detected. Check this computer's network connection.".into() }
                } else {
                    Row::Detail {
                        label: "LAN addresses".into(),
                        value: addresses.iter().take(4).map(ToString::to_string).collect::<Vec<_>>().join(", "),
                    }
                });
                checks.rows.push(Row::Notice {
                    tone: Tone::Info,
                    text:
                        "To verify LAN access, connect from Launcher on another device after setup."
                            .into(),
                });
            }
            let selected = usize::from(!available);
            let screen = with_choices(
                checks,
                &[
                    ("Continue", "", !available),
                    ("Choose another port", "", false),
                    ("Recheck", "", false),
                ],
                selected,
            );
            match choose(terminal, screen, selected)? {
                Answer::Next(0) => return Ok(Answer::Next(())),
                Answer::Next(1) => {
                    if let Answer::Next(port) = input(
                        terminal,
                        3,
                        "Choose a custom port",
                        "TCP port (1–65535, Ctrl+U clears)",
                        self.port.clone(),
                        |port| {
                            if available_port(port, self.local_only) {
                                Ok(())
                            } else {
                                Err("Enter an available TCP port between 1 and 65535.".into())
                            }
                        },
                    )? {
                        self.port = port;
                    }
                }
                Answer::Next(_) => {}
                Answer::Back => return Ok(Answer::Back),
            }
        }
    }

    fn review(&self, release: &str) -> crate::ui::View {
        let existing = self.existing();
        let mut review = view(
            5,
            if existing {
                "Review this Vesta update"
            } else {
                "Ready to set up your host"
            },
            "Review your choices before installing.",
        );
        let access = if existing {
            "Use saved settings".into()
        } else if self.local_only {
            format!("This computer only, TCP {}", self.port)
        } else {
            format!("Local network, TCP {}", self.port)
        };
        for (label, value) in [
            ("Release", release),
            (
                "Host name",
                if existing {
                    "Use saved name"
                } else {
                    self.name.as_deref().unwrap_or("Vesta Server")
                },
            ),
            ("Data directory", self.root.as_str()),
            ("Startup", self.startup.description()),
            ("Launcher access", &access),
        ] {
            review.rows.push(Row::Detail {
                label: label.into(),
                value: value.into(),
            });
        }
        if let Some(path) = self.import {
            review.rows.push(Row::Detail {
                label: "Grant read access to".into(),
                value: path.into(),
            });
        }
        let action = if existing {
            "Update Vesta Server"
        } else {
            "Install Vesta Server"
        };
        with_choices(
            review,
            &[
                (action, "", false),
                ("Go back", "", false),
                ("Cancel setup", "", false),
            ],
            2,
        )
    }
}

fn data_root(text: &str) -> Result<String> {
    let path = Path::new(text);
    if !path.is_absolute()
        || !text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_'))
        || path
            .components()
            .any(|component| component == Component::ParentDir)
    {
        return Err(
            "Enter an absolute directory using letters, digits, slashes, dashes or underscores."
                .into(),
        );
    }
    let path: PathBuf = path.components().collect();
    if path
        .ancestors()
        .any(|part| part.symlink_metadata().is_ok_and(|m| m.is_symlink()))
    {
        return Err("Choose a directory without symbolic links in its path.".into());
    }
    let path = path.to_string_lossy();
    if matches!(
        path.as_ref(),
        "/" | "/usr" | "/etc" | "/var" | "/home" | "/var/lib" | "/usr/local" | "/tmp" | "/srv"
    ) {
        return Err("Choose a dedicated directory for Vesta's data.".into());
    }
    Ok(path.into_owned())
}

fn available_port(text: &str, local_only: bool) -> bool {
    let address = if local_only {
        Ipv4Addr::LOCALHOST
    } else {
        Ipv4Addr::UNSPECIFIED
    };
    if text.len() > 5 || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    text.parse::<u16>()
        .is_ok_and(|port| port != 0 && TcpListener::bind((address, port)).is_ok())
}

fn lan_addresses() -> Vec<Ipv4Addr> {
    let Ok(output) = Command::new("ip")
        .args(["-o", "-4", "addr", "show", "up", "scope", "global"])
        .output()
    else {
        return vec![];
    };
    if !output.status.success() {
        return vec![];
    }
    let mut addresses: Vec<Ipv4Addr> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            if fields.nth(1)? == "lo" {
                return None;
            }
            fields.skip_while(|field| *field != "inet").nth(1)
        })
        .filter_map(|cidr| cidr.split_once('/')?.0.parse().ok())
        .collect();
    addresses.sort_unstable();
    addresses.dedup();
    addresses
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum InstalledState {
    Ready,
    Claimed,
    AtBoot,
    Manual,
}

#[derive(Deserialize)]
struct InstalledHost {
    state: InstalledState,
    root: String,
    name: Option<String>,
    port: u16,
    local_only: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PairingCode {
    code: String,
    expires_at: String,
}

fn pairing_code() -> Option<PairingCode> {
    let output = Command::new("/usr/local/bin/vesta")
        .args(["setup-code", "--json"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    serde_json::from_slice(&output.stdout).ok()
}

pub(crate) fn finish(terminal: &mut Terminal, result: &[u8]) -> Result<()> {
    let Ok(host) = serde_json::from_slice::<InstalledHost>(result) else {
        let mut screen = view(
            6,
            "Vesta Server installed",
            "Setup could not read the service details. Run sudo vesta host-status to check the host.",
        );
        screen.hint.clear();
        return terminal.show(&screen);
    };
    let (heading, description) = match host.state {
        InstalledState::Ready => (
            "Ready to connect",
            "In Launcher, open Servers and choose Set up a Vesta Server.",
        ),
        InstalledState::Claimed => (
            "Vesta Server is ready",
            "This host already has an owner. You can link another device from the host.",
        ),
        InstalledState::AtBoot => (
            "Vesta Server installed",
            "The host will start at the next boot. You can start it now to connect in Launcher.",
        ),
        InstalledState::Manual => (
            "Vesta Server installed",
            "Start the host before connecting in Launcher.",
        ),
    };
    let mut screen = view(6, heading, description);
    screen.hint.clear();
    if let Some(name) = host.name {
        screen.rows.push(Row::Detail {
            label: "Host name".into(),
            value: name,
        });
    }
    match host.state {
        InstalledState::Ready => {
            if let Some(pairing) = pairing_code() {
                let expires = pairing.expires_at.strip_suffix('Z')
                    .and_then(|value| value.split_once('T'))
                    .and_then(|(_, time)| time.get(..5))
                    .map(|time| format!("{time} UTC"))
                    .unwrap_or(pairing.expires_at);
                screen.rows.extend([
                    Row::Detail { label: "Setup code".into(), value: pairing.code },
                    Row::Detail { label: "Valid until".into(), value: expires },
                ]);
                screen.hint = "Need a new code? Run sudo vesta setup-code on this host.".into();
            } else {
                screen.rows.push(Row::Notice {
                    tone: Tone::Warning,
                    text: "Run sudo vesta setup-code on this host to create a pairing code.".into(),
                });
            }
            let addresses = if host.local_only { vec![Ipv4Addr::LOCALHOST] } else { lan_addresses() };
            if !addresses.is_empty() {
                let value = addresses.iter().take(4)
                    .map(|address| format!("{address}:{}", host.port))
                    .collect::<Vec<_>>().join(", ");
                screen.rows.push(Row::Detail { label: "Enter address".into(), value });
            } else {
                screen.rows.push(Row::Detail {
                    label: "TCP port".into(), value: host.port.to_string(),
                });
            }
        }
        InstalledState::Claimed => screen.rows.push(Row::Detail {
            label: "Link a device".into(), value: "sudo vesta link".into(),
        }),
        InstalledState::AtBoot => screen.rows.push(Row::Detail {
            label: "Start now".into(), value: "sudo systemctl start vesta.service".into(),
        }),
        InstalledState::Manual => screen.rows.push(Row::Detail {
            label: "Start now".into(),
            value: format!("sudo runuser -u vesta -- /usr/local/lib/vesta/current/vesta-agent host {}/host.toml", host.root),
        }),
    }
    terminal.show(&screen)
}

pub(crate) fn show_failure(terminal: &mut Terminal, error: &str) -> Result<()> {
    let mut screen = view(
        6,
        "Setup needs your attention",
        "Correct the issue and run setup again.",
    );
    screen.hint.clear();
    screen.rows.push(Row::Notice {
        tone: Tone::Error,
        text: error.into(),
    });
    terminal.show(&screen)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_check_refuses_an_occupied_ipv4_port() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port().to_string();
        assert!(!available_port(&port, true));
        assert!(!available_port(&port, false));
        assert!(!available_port("0", false));
    }
}
