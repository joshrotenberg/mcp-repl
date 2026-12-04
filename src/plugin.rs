//! Installs the bundled skill through each host's own plugin commands.

use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use clap::{Subcommand, ValueEnum};
use serde_json::{Value, json};

use crate::directories::Directories;
use crate::untrusted::sanitize;
use crate::{ExitStatus, skills};

const MARKETPLACE: &str = "mcp-repl-bundled";
const PLUGIN: &str = "mcp-repl@mcp-repl-bundled";
const DESCRIPTION: &str = "Discover, inspect, and call MCP tools with mcp-repl.";

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Subcommand)]
pub(crate) enum PluginCommand {
    /// Install or update the skill.
    Install {
        /// Set up one host. The default is every host whose CLI is on PATH.
        #[arg(long, value_enum)]
        host: Option<Provider>,
        /// Show the files and commands without changing anything.
        #[arg(long)]
        dry_run: bool,
    },
    /// Remove the skill.
    Uninstall {
        /// Remove it from one host. The default is every host whose CLI is on PATH.
        #[arg(long, value_enum)]
        host: Option<Provider>,
        /// Show the files and commands without changing anything.
        #[arg(long)]
        dry_run: bool,
    },
    /// Show where the skill is installed.
    Status {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Clone, Copy, PartialEq, ValueEnum)]
pub(crate) enum Provider {
    Claude,
    Codex,
}

pub(crate) fn run(command: PluginCommand) -> Result<ExitStatus> {
    match command {
        PluginCommand::Install { host, dry_run } => change(host, |host| host.install(dry_run)),
        PluginCommand::Uninstall { host, dry_run } => change(host, |host| host.uninstall(dry_run)),
        PluginCommand::Status { json } => {
            let hosts: Vec<_> = Host::select(None)?.iter().map(Host::status).collect();
            if json {
                println!("{}", json!({"hosts": hosts}));
            } else {
                for host in &hosts {
                    println!("{}", sanitize(&describe(host)));
                }
            }
            let failed = hosts.iter().any(|host| host["error"].is_string());
            Ok(if failed {
                ExitStatus::Server
            } else {
                ExitStatus::Success
            })
        }
    }
}

/// Changes every selected host, even when one of them fails.
fn change(only: Option<Provider>, action: impl Fn(&Host) -> Result<()>) -> Result<ExitStatus> {
    let mut status = ExitStatus::Success;
    for host in Host::select(only)? {
        if let Err(error) = action(&host) {
            eprintln!("error: {}", sanitize(&error.to_string()));
            status = ExitStatus::Server;
        }
    }
    Ok(status)
}

fn describe(status: &Value) -> String {
    let host = status["host"].as_str().unwrap_or_default();
    if let Some(error) = status["error"].as_str() {
        return format!("{host}: unknown. {error}");
    }
    let Some(version) = status["version"].as_str() else {
        return format!("{host}: not installed");
    };
    let disabled = if status["enabled"] == false {
        ", disabled"
    } else {
        ""
    };
    let state = if status["current"] == true {
        "current"
    } else {
        "outdated. Run mcp-repl plugin install to update it."
    };
    format!("{host}: installed {version}{disabled}, {state}")
}

struct Host {
    provider: Provider,
    name: &'static str,
    program: PathBuf,
    /// The local marketplace that holds this host's package.
    root: PathBuf,
    /// The marketplace that mcp-repl 0.5 and earlier used.
    old_root: PathBuf,
}

impl Host {
    fn select(only: Option<Provider>) -> Result<Vec<Self>> {
        let directories = Directories::current();
        let (data, state) = directories
            .data_home()
            .zip(directories.state_home())
            .ok_or("cannot locate the mcp-repl data directory")?;
        let hosts: Vec<_> = [(Provider::Claude, "claude"), (Provider::Codex, "codex")]
            .into_iter()
            .filter(|(provider, _)| only.is_none_or(|only| only == *provider))
            .filter_map(|(provider, name)| {
                Some(Self {
                    provider,
                    name,
                    program: crate::find_program(name)?,
                    root: data.join("mcp-repl").join("plugin").join(name),
                    old_root: state.join("mcp-repl").join("plugins").join(name),
                })
            })
            .collect();
        if hosts.is_empty() {
            return Err("no host found: the claude or codex CLI must be on PATH".into());
        }
        Ok(hosts)
    }

    fn install(&self, dry_run: bool) -> Result<()> {
        let (version, files) = package(self.provider);
        for (name, content) in files {
            let path = self.root.join(name);
            if dry_run {
                println!("write {}", path.display());
                continue;
            }
            fs::create_dir_all(path.parent().expect("package files are in a directory"))?;
            fs::write(path, content)?;
        }
        let root = self.root.to_str().ok_or("the data path is not UTF-8")?;
        let registered = self.marketplace();
        let moved = match &registered {
            Ok(path) => path.as_ref().is_some_and(|path| *path != self.root),
            // Codex cannot list a marketplace whose folder is gone, but its error names it.
            Err(error) => error.to_string().contains(MARKETPLACE),
        };
        if moved {
            // Codex refuses to move a marketplace. The plugin may not be installed.
            let _ = self.change(&[self.remove_verb(), PLUGIN], dry_run);
            self.change(&["marketplace", "remove", MARKETPLACE], dry_run)?;
        }
        self.change(&["marketplace", "add", root], dry_run)?;
        match self.provider {
            Provider::Claude => {
                self.change(&["install", PLUGIN], dry_run)?;
                self.change(&["update", PLUGIN], dry_run)?;
            }
            Provider::Codex => self.change(&["add", PLUGIN], dry_run)?,
        }
        self.remove_old_files(registered, dry_run)?;
        if !dry_run {
            println!(
                "{}: installed {version}. Restart open sessions to load it.",
                self.name
            );
        }
        Ok(())
    }

    fn uninstall(&self, dry_run: bool) -> Result<()> {
        // Codex cannot list anything once a package folder is gone, but can still remove it.
        let installed = self.installed().map_or(true, |plugin| plugin.is_some());
        let marketplace = self.marketplace();
        let registered = marketplace.as_ref().map_or(true, Option::is_some);
        if installed {
            self.change(&[self.remove_verb(), PLUGIN], dry_run)?;
        }
        if registered {
            self.change(&["marketplace", "remove", MARKETPLACE], dry_run)?;
        }
        remove(&self.root, dry_run)?;
        self.remove_old_files(marketplace, dry_run)?;
        if !dry_run {
            let state = if installed || registered {
                "removed"
            } else {
                "not installed"
            };
            println!("{}: {state}", self.name);
        }
        Ok(())
    }

    fn remove_verb(&self) -> &'static str {
        match self.provider {
            Provider::Claude => "uninstall",
            Provider::Codex => "remove",
        }
    }

    /// Deletes the files of mcp-repl 0.5 if this host profile used them.
    fn remove_old_files(&self, registered: Result<Option<PathBuf>>, dry_run: bool) -> Result<()> {
        if registered.is_ok_and(|path| path.as_ref() == Some(&self.old_root)) {
            remove(&self.old_root, dry_run)?;
            remove(&self.old_root.with_extension("json"), dry_run)?;
            remove(&self.old_root.with_extension("lock"), dry_run)?;
        }
        Ok(())
    }

    /// The folder that the host has registered for the marketplace.
    fn marketplace(&self) -> Result<Option<PathBuf>> {
        let list = self.plugin(&["marketplace", "list", "--json"])?;
        let list: Value = serde_json::from_slice(&list)?;
        let (rows, path) = match self.provider {
            Provider::Claude => (&list, "path"),
            Provider::Codex => (&list["marketplaces"], "root"),
        };
        Ok(rows
            .as_array()
            .ok_or_else(|| format!("{} returned an unknown marketplace list", self.name))?
            .iter()
            .find(|row| row["name"] == MARKETPLACE)
            .map(|row| PathBuf::from(row[path].as_str().unwrap_or_default())))
    }

    fn status(&self) -> Value {
        match self.installed() {
            Ok(Some(plugin)) => json!({
                "host": self.name,
                "installed": true,
                "enabled": plugin["enabled"] != false,
                "version": plugin["version"],
                "current": plugin["version"] == package(self.provider).0,
            }),
            Ok(None) => json!({"host": self.name, "installed": false}),
            Err(error) => json!({"host": self.name, "error": error.to_string()}),
        }
    }

    /// The host's record of the installed plugin.
    fn installed(&self) -> Result<Option<Value>> {
        let list: Value = serde_json::from_slice(&self.plugin(&["list", "--json"])?)?;
        let (rows, id) = match self.provider {
            Provider::Claude => (&list, "id"),
            Provider::Codex => (&list["installed"], "pluginId"),
        };
        Ok(rows
            .as_array()
            .ok_or_else(|| format!("{} returned an unknown plugin list", self.name))?
            .iter()
            .find(|row| row[id] == PLUGIN)
            .cloned())
    }

    fn change(&self, args: &[&str], dry_run: bool) -> Result<()> {
        if dry_run {
            println!("run {} plugin {}", self.name, args.join(" "));
            return Ok(());
        }
        self.plugin(args).map(drop)
    }

    fn plugin(&self, args: &[&str]) -> Result<Vec<u8>> {
        let output = Command::new(&self.program)
            .arg("plugin")
            .args(args)
            .env_remove("MCP_BEARER")
            .stdin(Stdio::null())
            .output()?;
        if output.status.success() {
            return Ok(output.stdout);
        }
        Err(format!(
            "{} plugin {} failed: {}{}",
            self.name,
            args.join(" "),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr).trim_end(),
        )
        .into())
    }
}

fn remove(path: &Path, dry_run: bool) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    if dry_run {
        println!("remove {}", path.display());
    } else if path.is_dir() {
        fs::remove_dir_all(path)?;
    } else {
        fs::remove_file(path)?;
    }
    Ok(())
}

/// The package files, relative to the host's marketplace, and their version.
fn package(provider: Provider) -> (String, Vec<(&'static str, String)>) {
    let driver = skills::SESSION_DRIVER.replace(
        "@SESSION_DRIVER_MIN_REPL_VERSION@",
        env!("CARGO_PKG_VERSION"),
    );
    // Hosts cache a package by version, so a change needs a new one.
    let mut hash = DefaultHasher::new();
    (skills::OVERVIEW, &driver).hash(&mut hash);
    let version = format!("{}+{:016x}", env!("CARGO_PKG_VERSION"), hash.finish());
    let mut manifest = json!({
        "name": "mcp-repl", "version": version, "description": DESCRIPTION
    });
    let (marketplace, manifest) = match provider {
        Provider::Claude => (
            (
                ".claude-plugin/marketplace.json",
                json!({
                    "name": MARKETPLACE, "owner": {"name": "mcp-repl"}, "description": DESCRIPTION,
                    "plugins": [{"name": "mcp-repl", "source": "./mcp-repl", "description": DESCRIPTION}]
                }),
            ),
            ("mcp-repl/.claude-plugin/plugin.json", manifest),
        ),
        Provider::Codex => {
            manifest["skills"] = json!("./skills/");
            (
                (
                    ".agents/plugins/marketplace.json",
                    json!({
                        "name": MARKETPLACE, "interface": {"displayName": "mcp-repl"},
                        "plugins": [{
                            "name": "mcp-repl",
                            "source": {"source": "local", "path": "./mcp-repl"},
                            "policy": {"installation": "AVAILABLE", "authentication": "ON_INSTALL"},
                            "category": "Developer Tools"
                        }]
                    }),
                ),
                ("mcp-repl/.codex-plugin/plugin.json", manifest),
            )
        }
    };
    let mut files = vec![
        (
            "mcp-repl/skills/mcp-repl/SKILL.md",
            skills::OVERVIEW.to_owned(),
        ),
        // Agents import the driver, so it needs to be on disk.
        ("mcp-repl/skills/mcp-repl/scripts/session_driver.py", driver),
    ];
    for (name, content) in [marketplace, manifest] {
        files.push((name, format!("{content:#}\n")));
    }
    (version, files)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes the packages to `target/agent-eval-bundle` for `scripts/agent_eval`.
    #[test]
    #[ignore = "writes files; run by scripts/agent_eval"]
    fn render_bundle_for_eval() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/agent-eval-bundle");
        let _ = fs::remove_dir_all(&root);
        for (name, provider) in [("claude", Provider::Claude), ("codex", Provider::Codex)] {
            for (path, content) in package(provider).1 {
                let path = root.join(name).join(path);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, content).unwrap();
            }
        }
    }

    #[test]
    fn the_session_driver_requires_this_version() {
        let (_, files) = package(Provider::Claude);
        let (_, driver) = files
            .iter()
            .find(|(name, _)| name.ends_with("session_driver.py"))
            .unwrap();
        let minimum = format!("MIN_REPL_VERSION = \"{}\"", env!("CARGO_PKG_VERSION"));
        assert!(driver.contains(&minimum));
    }
}
