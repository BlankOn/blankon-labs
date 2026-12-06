//! Running system commands, with a dry-run mode that only prints them.

use anyhow::{bail, Context, Result};
use std::path::Path;
use std::process::Command;

pub struct Runner {
    pub dry_run: bool,
}

impl Runner {
    /// Prints a step heading.
    pub fn step(&self, n: u32, title: &str) {
        println!("\n==> Step {n}: {title}");
    }

    pub fn note(&self, msg: &str) {
        println!("    {msg}");
    }

    /// Runs a command that changes the system. Printed always; skipped in dry run.
    pub fn run(&self, prog: &str, args: &[&str]) -> Result<()> {
        println!("    $ {}", shell_line(prog, args));
        if self.dry_run {
            return Ok(());
        }
        let status = Command::new(prog)
            .args(args)
            .status()
            .with_context(|| format!("starting {prog}"))?;
        if !status.success() {
            bail!("{} failed with {status}", shell_line(prog, args));
        }
        Ok(())
    }

    /// Like `run`, but a failure is only reported, not fatal.
    pub fn run_ok(&self, prog: &str, args: &[&str]) {
        if let Err(e) = self.run(prog, args) {
            println!("    (ignored: {e})");
        }
    }

    /// A step that only applies on some systems (stopping a service that
    /// may not exist): shown when it did something, silent when it failed.
    pub fn run_optional(&self, prog: &str, args: &[&str]) {
        if self.dry_run {
            println!("    $ {}   (if it applies)", shell_line(prog, args));
            return;
        }
        if Command::new(prog).args(args).output().is_ok_and(|o| o.status.success()) {
            println!("    $ {}", shell_line(prog, args));
        }
    }

    /// Writes a file. Shows the content in dry run.
    pub fn write(&self, path: &Path, content: &str) -> Result<()> {
        println!("    write {}", path.display());
        if self.dry_run {
            for line in content.lines() {
                println!("      | {line}");
            }
            return Ok(());
        }
        std::fs::write(path, content).with_context(|| format!("writing {}", path.display()))
    }

    pub fn mkdir(&self, path: &Path) -> Result<()> {
        println!("    mkdir -p {}", path.display());
        if self.dry_run {
            return Ok(());
        }
        std::fs::create_dir_all(path).with_context(|| format!("creating {}", path.display()))
    }
}

/// Runs a read-only command and returns its stdout. Used for probing; runs even in dry run.
pub fn output(prog: &str, args: &[&str]) -> Result<String> {
    let out = Command::new(prog)
        .args(args)
        .output()
        .with_context(|| format!("starting {prog}"))?;
    if !out.status.success() {
        bail!(
            "{} failed: {}",
            shell_line(prog, args),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn shell_line(prog: &str, args: &[&str]) -> String {
    let mut s = prog.to_string();
    for a in args {
        s.push(' ');
        if a.is_empty() || a.contains(|c: char| c.is_whitespace() || "'\"$`\\".contains(c)) {
            s.push('\'');
            s.push_str(&a.replace('\'', r"'\''"));
            s.push('\'');
        } else {
            s.push_str(a);
        }
    }
    s
}
