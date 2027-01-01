//! Commands for whoever owns the server: getting back in, and keeping a copy of the secret key.
//! Root on the machine is the proof of ownership, so none of them asks for a password, and the ones
//! for users work without the secret key.

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use rhinoserve_core::auth;
use rhinoserve_core::db::Db;
use rhinoserve_core::models::User;
use rhinoserve_core::secrets::SecretKey;
use std::io::{IsTerminal, Read};
use std::path::Path;

#[derive(Subcommand)]
pub enum UserCommand {
    /// Turn off two-factor sign-in for someone who lost their phone and their recovery codes.
    DisableTwoFactor {
        #[arg(long)]
        username: String,
    },
    /// Set a new password for someone who forgot theirs.
    ResetPassword {
        #[arg(long)]
        username: String,
        /// Read the password from stdin instead of prompting (for scripts).
        #[arg(long)]
        password_stdin: bool,
    },
}

#[derive(Subcommand)]
pub enum KeyCommand {
    /// Print the recovery key. Keep it somewhere else: without it, a copy of the database cannot
    /// give back the variables, webhook secrets and tokens in it.
    Export,
    /// Put the secret key back from its recovery key, which is read from stdin.
    Import,
    /// List the stored secrets that cannot be read, and with --delete remove them so that they can be
    /// entered again. Without it, nothing is changed.
    ClearUnreadable {
        /// Remove the values listed. This cannot be undone.
        #[arg(long)]
        delete: bool,
        /// Needed as well when the key file is missing or reads nothing: then every stored secret goes.
        #[arg(long)]
        key_is_lost: bool,
    },
}

pub fn user(db: &Db, command: UserCommand) -> Result<()> {
    let find = |name: &str| -> Result<User> {
        let found = db.user_by_name(name.trim())?;
        found.map(|(user, _)| user).with_context(|| format!("there is no user `{}` in {}", name.trim(), db.describe()))
    };
    match command {
        UserCommand::DisableTwoFactor { username } => {
            let user = find(&username)?;
            if !db.disable_two_factor(user.id, None)? {
                println!("two-factor sign-in was not on for `{}`; nothing changed", user.username);
                return Ok(());
            }
            // The lost phone may still be signed in.
            db.end_sessions(user.id)?;
            db.audit("command line", "", "account.two_factor", &user.username, "off")?;
            println!("two-factor sign-in is off for `{}`, and they were signed out everywhere", user.username);
            println!("sign in with the password, then set it up again on the Account page");
        }
        UserCommand::ResetPassword { username, password_stdin } => {
            let user = find(&username)?;
            let password = read_password(password_stdin)?;
            db.set_password(user.id, None, &auth::hash_password(&password)?, None)?;
            db.audit("command line", "", "account.password", &user.username, "reset")?;
            println!("the password of `{}` is changed, and they were signed out everywhere", user.username);
            if db.two_factor_on(user.id)? {
                println!("two-factor sign-in is still on. To turn it off: rhinoserve user disable-two-factor --username {}", user.username);
            }
        }
    }
    Ok(())
}

/// A new password, from stdin or asked for twice.
pub fn read_password(from_stdin: bool) -> Result<String> {
    let password = if from_stdin {
        let mut s = String::new();
        std::io::stdin().read_to_string(&mut s)?;
        s.trim_end_matches(['\n', '\r']).to_string()
    } else if std::io::stdin().is_terminal() {
        let first = rpassword::prompt_password("Password: ")?;
        let second = rpassword::prompt_password("Repeat password: ")?;
        if first != second {
            bail!("passwords do not match");
        }
        first
    } else {
        bail!("no terminal to prompt on; pass --password-stdin and pipe the password in");
    };
    auth::check_new_password(&password).map_err(anyhow::Error::msg)?;
    Ok(password)
}

pub fn export_key(path: &Path) -> Result<()> {
    let Some(key) = SecretKey::load(path)? else {
        bail!("there is no secret key at {}. It is created the first time `rhinoserve serve` starts", path.display());
    };
    // Only the key goes to stdout, so that it can be piped somewhere safe.
    eprintln!("This is the recovery key of {}. Anyone who has it and a copy of the database can read every secret.", path.display());
    println!("{}", key.to_recovery_key());
    Ok(())
}

pub fn import_key(db: &Db, path: &Path) -> Result<()> {
    if std::io::stdin().is_terminal() {
        eprint!("Recovery key: ");
    }
    let mut text = String::new();
    std::io::stdin().read_line(&mut text)?;
    let replaced = db.import_key(path, &text)?;
    // Names the database, so that forgetting --database-url is noticed.
    println!("the secret key is in place at {}, checked against {}", path.display(), db.describe());
    if let Some(old) = replaced {
        println!("the key that was there is kept as {}", old.display());
    }
    println!("restart rhinoserve to use it");
    Ok(())
}

pub fn clear_unreadable(db: &Db, path: &Path, delete: bool, key_is_lost: bool) -> Result<()> {
    let found = db.clear_unreadable(path, delete, key_is_lost)?;
    if found.values.is_empty() {
        println!("every secret in {} can be read with {}; nothing to do", db.describe(), path.display());
        return Ok(());
    }
    println!("in {}, these cannot be read with {} (a project's number is the one in its address on the dashboard):", db.describe(), path.display());
    for value in &found.values {
        println!("  {value}");
    }
    if found.removed {
        db.audit("command line", "", "secrets.clear", "unreadable secrets", &found.values.join(", "))?;
        println!("they are removed. Enter them again on the dashboard before the next deploy of those projects");
        if let Some(moved) = found.moved_key {
            println!("the damaged key file is kept as {}", moved.display());
        }
        return Ok(());
    }
    if found.key_works {
        println!("nothing was changed. The key is right, so these values are damaged. If a backup of the database has good ones, use that.");
        println!("to remove them for good: rhinoserve key clear-unreadable --delete");
        println!("removing a user's two-factor key turns two-factor sign-in off for them.");
        return Ok(());
    }
    println!("nothing was changed. That is every secret there, so the key file is missing, damaged or the wrong one.");
    println!("if you have the recovery key, `rhinoserve key import` brings all of them back.");
    println!("if the key is lost for good, make a copy of the database, then run `rhinoserve key clear-unreadable --delete --key-is-lost`. It removes all of them, and turns two-factor sign-in off.");
    if delete {
        bail!("nothing was removed, because --key-is-lost was not given");
    }
    Ok(())
}
