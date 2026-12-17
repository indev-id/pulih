//! Any program that writes a backup to its standard output.

use super::{Restore, Work};
use crate::process::Tool;
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::io::{Read, Write};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub run: Vec<String>,
    /// Reads the backup from its standard input.
    pub restore: Option<Vec<String>>,
    /// Of the decrypted backup, such as `snapshot`.
    pub extension: Option<String>,
}

fn tool(command: &[String]) -> Result<Tool> {
    let [program, args @ ..] = command else {
        bail!("the command is empty; write for example [\"etcdctl\", \"...\"]");
    };
    Ok(Tool::new(program).args(args.iter().cloned()))
}

impl Config {
    pub fn check(&self) -> Result<()> {
        tool(&self.run).context("run")?;
        if let Some(restore) = &self.restore {
            tool(restore).context("restore")?;
        }
        if let Some(extension) = &self.extension
            && (extension.is_empty() || !extension.chars().all(|c| c.is_ascii_alphanumeric()))
        {
            bail!("extension may only have letters and digits");
        }
        Ok(())
    }

    /// Only the program, because arguments may have secrets.
    pub fn describe(&self) -> String {
        self.run.first().cloned().unwrap_or_default()
    }

    pub fn dump(&self, out: &mut dyn Write, work: &Work) -> Result<Vec<String>> {
        tool(&self.run)?.output_to(out, work.deadline)?;
        Ok(Vec::new())
    }

    pub fn restore(&self, input: &mut dyn Read, restore: &Restore) -> Result<Vec<String>> {
        let command = self.restore.as_ref().context(
            "this backup has no `restore` command in the configuration. Use `pulih download`",
        )?;
        tool(command)?
            .args(restore.extra.iter().cloned())
            .input_from(input, restore.work.deadline)?;
        Ok(Vec::new())
    }

    pub fn test(&self) -> Result<String> {
        let program = self.describe();
        if !Tool::exists(&program) {
            bail!("the program `{program}` is not installed here");
        }
        Ok(format!("{program} is installed; not run"))
    }
}
