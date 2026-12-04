//! Stands in for the `claude` and `codex` plugin commands. It keeps its state
//! and a log of its commands in the working directory.
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

use serde_json::json;

const PLUGIN: &str = "mcp-repl@mcp-repl-bundled";

pub fn run(claude: bool) -> Result<(), tower_mcp::BoxError> {
    assert!(std::env::var_os("MCP_BEARER").is_none());
    let file = |extension: &str| {
        let name = if claude { "claude" } else { "codex" };
        PathBuf::from(format!("{name}.{extension}"))
    };
    let registered = file("registered");
    let installed = file("installed");
    let args: Vec<_> = std::env::args().skip(1).collect();
    let mut log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(file("log"))?;
    writeln!(log, "{}", args.join(" "))?;
    if file("broken").exists() {
        return Err("synthetic \u{1b}[2Jfailure".into());
    }
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["plugin", "marketplace", "add", path] => {
            // Both hosts keep one folder per marketplace name. Codex refuses another.
            if fs::read_to_string(&registered).is_ok_and(|old| old != *path) {
                return Err("already added from a different source".into());
            }
            fs::write(registered, path)?;
        }
        ["plugin", "marketplace", "remove", "mcp-repl-bundled"] => fs::remove_file(registered)?,
        ["plugin", "marketplace", "list", "--json"] => {
            let key = if claude { "path" } else { "root" };
            let mut rows = Vec::new();
            if let Ok(path) = fs::read_to_string(registered) {
                rows.push(json!({"name": "mcp-repl-bundled", key: path}));
            }
            let list = json!(rows);
            println!(
                "{}",
                if claude {
                    list
                } else {
                    json!({"marketplaces": list})
                }
            );
        }
        ["plugin", "install" | "update" | "add", PLUGIN] => {
            assert!(registered.exists());
            fs::write(installed, "")?;
        }
        ["plugin", "uninstall" | "remove", PLUGIN] => fs::remove_file(installed)?,
        ["plugin", "list", "--json"] => {
            let id = if claude { "id" } else { "pluginId" };
            let mut rows = Vec::new();
            if installed.exists() {
                rows.push(json!({id: PLUGIN, "enabled": true, "version": "0.0.1"}));
            }
            let list = json!(rows);
            println!(
                "{}",
                if claude {
                    list
                } else {
                    json!({"installed": list})
                }
            );
        }
        _ => panic!("unexpected host command {args:?}"),
    }
    Ok(())
}
