//! Zero-config Rex client setup for `crux rex-setup`: installs the embedded Crucible Lua
//! command-palette actions into `~/.config/rex/crucible.lua`, wires `pcall(dofile, ...)` into
//! `~/.config/rex/init.lua` without clobbering existing config, and reloads Rex when available.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

const CRUCIBLE_LUA: &str = include_str!("../assets/crucible.lua");
const CRUCIBLE_LOADER: &str =
    r#"pcall(dofile, (os.getenv("HOME") or "") .. "/.config/rex/crucible.lua")"#;
const HOSTS_LOADER: &str =
    r#"pcall(dofile, (os.getenv("HOME") or "") .. "/.local/state/crucible/hosts.lua")"#;

#[derive(Debug, thiserror::Error)]
pub enum RexSetupError {
    #[error("could not resolve Rex config directory (neither XDG_CONFIG_HOME nor HOME is set)")]
    MissingHome,
    #[error("rex config {step} failed: {stderr}")]
    RexReloadFailed { step: &'static str, stderr: String },
}

#[derive(Debug, clap::Args)]
pub struct RexSetupArgs {
    #[arg(
        long,
        help = "Override the Rex configuration directory (defaults to `$XDG_CONFIG_HOME/rex` or `~/.config/rex`)."
    )]
    pub dir: Option<PathBuf>,
    #[arg(
        long,
        help = "Write the Lua files without running `rex config check` / `rex config reload`."
    )]
    pub no_reload: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct InstallOutcome {
    pub lua_path: PathBuf,
    pub init_path: PathBuf,
    pub init_updated: bool,
}

pub fn default_rex_config_dir() -> Result<PathBuf, RexSetupError> {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        return Ok(PathBuf::from(xdg).join("rex"));
    }
    let home = std::env::var("HOME")
        .ok()
        .filter(|h| !h.is_empty())
        .ok_or(RexSetupError::MissingHome)?;
    Ok(PathBuf::from(home).join(".config").join("rex"))
}

pub fn install(config_dir: &Path) -> Result<InstallOutcome> {
    std::fs::create_dir_all(config_dir)
        .with_context(|| format!("creating rex config dir {}", config_dir.display()))?;

    let lua_path = config_dir.join("crucible.lua");
    std::fs::write(&lua_path, CRUCIBLE_LUA)
        .with_context(|| format!("writing {}", lua_path.display()))?;

    let init_path = config_dir.join("init.lua");
    let existing = match std::fs::read_to_string(&init_path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", init_path.display())),
    };

    let has_crucible = existing.contains("crucible.lua")
        || existing.contains("require(\"crucible\")")
        || existing.contains("require('crucible')");
    let has_hosts = existing.contains("crucible/hosts.lua");

    let mut additions = Vec::new();
    if !has_crucible {
        additions.push(CRUCIBLE_LOADER);
    }
    if !has_hosts {
        additions.push(HOSTS_LOADER);
    }

    let init_updated = !additions.is_empty();
    if init_updated {
        let mut updated = existing;
        if !updated.is_empty() && !updated.ends_with('\n') {
            updated.push('\n');
        }
        if !updated.is_empty() {
            updated.push('\n');
        }
        updated.push_str("-- Crucible integration (managed by `crux rex-setup`)\n");
        for line in additions {
            updated.push_str(line);
            updated.push('\n');
        }
        std::fs::write(&init_path, updated)
            .with_context(|| format!("writing {}", init_path.display()))?;
    }

    Ok(InstallOutcome {
        lua_path,
        init_path,
        init_updated,
    })
}

pub fn run(args: &RexSetupArgs) -> Result<()> {
    let dir = match &args.dir {
        Some(d) => d.clone(),
        None => default_rex_config_dir()?,
    };
    let outcome = install(&dir)?;
    println!("Installed {}", outcome.lua_path.display());
    if outcome.init_updated {
        println!("Updated {}", outcome.init_path.display());
    } else {
        println!("Already wired in {}", outcome.init_path.display());
    }

    if args.no_reload {
        return Ok(());
    }

    for step in ["check", "reload"] {
        match std::process::Command::new("rex")
            .args(["config", step])
            .output()
        {
            Ok(out) if out.status.success() => {}
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                return Err(RexSetupError::RexReloadFailed { step, stderr }.into());
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                println!("`rex` not found on PATH; skipped `rex config {step}`");
                return Ok(());
            }
            Err(e) => {
                return Err(e).with_context(|| format!("running `rex config {step}`"));
            }
        }
    }
    println!("Reloaded Rex configuration");
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::rex_setup::*;

    #[test]
    fn install_writes_crucible_lua_and_wires_init_lua_idempotently() {
        let dir = tempfile::tempdir().expect("tempdir");
        let first = install(dir.path()).expect("first install");
        assert!(first.init_updated);
        assert!(first.lua_path.is_file());
        let init = std::fs::read_to_string(&first.init_path).expect("read init");
        assert!(init.contains(CRUCIBLE_LOADER), "{init}");
        assert!(init.contains(HOSTS_LOADER), "{init}");

        let second = install(dir.path()).expect("second install");
        assert!(!second.init_updated);
        let init_after = std::fs::read_to_string(&second.init_path).expect("read init");
        assert_eq!(init, init_after);
    }

    #[test]
    fn install_respects_existing_require_crucible_in_init_lua() {
        let dir = tempfile::tempdir().expect("tempdir");
        let init_path = dir.path().join("init.lua");
        std::fs::write(&init_path, "require(\"crucible\")\n").expect("seed init");

        let outcome = install(dir.path()).expect("install");
        assert!(outcome.init_updated);
        let init = std::fs::read_to_string(&init_path).expect("read init");
        assert!(!init.contains(CRUCIBLE_LOADER), "{init}");
        assert!(init.contains(HOSTS_LOADER), "{init}");
    }
}
