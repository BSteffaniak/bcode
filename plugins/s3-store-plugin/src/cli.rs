//! `bcode s3-store`: choosing the bucket.
use crate::s3::{self, Bucket};
use bcode_plugin_sdk::{StaticCliFuture, StaticCliOutcome, StaticCliRegistration};
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use std::io::{BufRead as _, IsTerminal as _};

#[derive(Debug, Parser)]
#[command(
    name = "s3-store",
    about = "Keep prepared machines in an S3-compatible bucket"
)]
struct Cli {
    #[command(subcommand)]
    command: Operation,
}

#[derive(Debug, Subcommand)]
enum Operation {
    /// Use a bucket. Asks for its access key, or reads the key's ID and secret as two lines of
    /// standard input when they are piped in.
    Login {
        /// The bucket's address, such as `https://ACCOUNT.r2.cloudflarestorage.com/BUCKET`. Asked for
        /// when left out, if standard input is a terminal.
        address: Option<String>,
        /// The service's name for its region [default: the one named in the address, auto for R2,
        /// or else us-east-1].
        #[arg(long)]
        region: Option<String>,
    },
    /// Forget the bucket and its key. Its files stay.
    Logout,
}

/// The command contribution for statically linked hosts.
#[must_use]
pub fn registration() -> StaticCliRegistration {
    StaticCliRegistration {
        requires_daemon: |_| false,
        command: Cli::command,
        invoke,
        invoke_with_execution: None,
    }
}

fn invoke(matches: clap::ArgMatches) -> StaticCliFuture {
    Box::pin(async move {
        let cli = Cli::from_arg_matches(&matches).map_err(|error| error.to_string())?;
        match cli.command {
            Operation::Login { address, region } => {
                let address = address.map_or_else(ask_address, Ok)?;
                let (key_id, secret) = key()?;
                let bucket = Bucket::new(&address, region, key_id, secret)?;
                bucket.check()?;
                s3::save(&bucket)?;
                println!("Prepared machines are kept in {}.", bucket.address());
            }
            Operation::Logout => s3::forget()?,
        }
        Ok(StaticCliOutcome::default())
    })
}

fn ask_address() -> Result<String, String> {
    if !std::io::stdin().is_terminal() {
        return Err("name the bucket's address".to_owned());
    }
    eprint!("Bucket address, such as https://ACCOUNT.r2.cloudflarestorage.com/BUCKET: ");
    let mut address = String::new();
    std::io::stdin()
        .read_line(&mut address)
        .map_err(|error| error.to_string())?;
    Ok(address)
}

fn key() -> Result<(String, String), String> {
    let text = |error: std::io::Error| error.to_string();
    if std::io::stdin().is_terminal() {
        let key_id = rpassword::prompt_password("Access key ID: ").map_err(text)?;
        let secret = rpassword::prompt_password("Secret access key: ").map_err(text)?;
        return Ok((key_id, secret));
    }
    let mut lines = std::io::stdin().lock().lines();
    let mut line = || {
        lines
            .next()
            .ok_or("standard input needs the key's ID and its secret on two lines")?
            .map_err(text)
    };
    Ok((line()?, line()?))
}
