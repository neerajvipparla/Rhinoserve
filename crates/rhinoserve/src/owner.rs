//! Commands for whoever owns the server: getting back in, and keeping a copy of the secret key.
//! Root on the machine is the proof of ownership, so none of them asks for a password, and the ones
//! for users work without the secret key.

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use rhinoserve_core::auth;
use rhinoserve_core::db::Db;
use rhinoserve_core::models::User;
use rhinoserve_core::secrets::{KeyFit, SecretKey};
use rhinoserve_web::{domaincheck, setup, ui};
use std::io::{IsTerminal, Read};
use std::net::SocketAddr;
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
        /// Needed as well unless the key file is known to be this database's: another recovery key may
        /// still read the values.
        #[arg(long)]
        key_is_lost: bool,
    },
}

/// Make a new setup link, and say how to open it safely. Its code is a secret until it is used, so
/// the text is for the owner's terminal and never for a log.
pub fn setup_link(db: &Db, bind: SocketAddr) -> Result<String> {
    let code = auth::new_token();
    if !db.set_setup_link(&auth::sha256_hex(&code), setup::LINK_TTL)? {
        bail!("this server is set up already, so there is no setup link. Forgot your password? Run: rhinoserve user reset-password --username <name>");
    }
    let address = domaincheck::own_public_address().map_or_else(|| "<this server's address>".into(), |ip| ip.to_string());
    let port = bind.port();
    let mut text = format!(
        "Set up Rhino Serve in your browser. This link makes the first account: it works once, in the next hour, so do not share it.\n\n\
         1. On your own computer, open a terminal, run this, and leave it open:\n\n     {}\n\n\
         2. Then open this in a browser on the same computer:\n\n     http://localhost:{port}/setup#{code}\n\n\
         Why SSH: this server has no HTTPS yet, and SSH encrypts what you type. The setup can turn HTTPS on.",
        ui::ssh_tunnel(bind, &address)
    );
    if !bind.ip().is_loopback() {
        let host = if bind.ip().is_unspecified() { address } else { bind.ip().to_string() };
        let host = if host.contains(':') { format!("[{host}]") } else { host };
        text.push_str(&format!(
            "\n\nWithout SSH, only on a network you trust:\n\n     http://{host}:{port}/setup#{code}\n\n\
             That is not encrypted: anyone between you and the server can read your password, or take the link first."
        ));
    }
    Ok(text)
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
        // A server that is running may still have another key in memory, and would encrypt them with that.
        println!("they are removed. Restart rhinoserve first, then enter them again on the dashboard before the next deploy of those projects. What is saved before the restart may be unreadable after it");
        if let Some(moved) = found.moved_key {
            println!("the damaged key file is kept as {}", moved.display());
        }
        return Ok(());
    }
    println!("nothing was changed. They are damaged, or encrypted with another key.");
    let (why, command) = match found.key {
        KeyFit::Belongs => ("the key file belongs to this database, so they may have been copied from another server, or a backup of this one may still have good ones.", "--delete"),
        KeyFit::Unsure => ("the key file reads other secrets here, but this database is not marked as belonging to it, so the database may come from another server.", "--delete --key-is-lost"),
        KeyFit::OpensNothing => ("that is every secret there, so the key file is missing, damaged or the wrong one.", "--delete --key-is-lost"),
    };
    println!("{why}");
    if found.key != KeyFit::Belongs {
        println!("first try every recovery key you have with `rhinoserve key import`: the right one brings them back, and one that reads nothing here is refused.");
    }
    println!("to remove them for good, make a copy of the database, then run `rhinoserve key clear-unreadable {command}`.");
    println!("removing a user's two-factor key turns two-factor sign-in off for them.");
    if delete && found.key != KeyFit::Belongs {
        bail!("nothing was removed, because --key-is-lost was not given");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_setup_link_is_offered_through_ssh_first_and_in_the_open_only_with_a_warning() {
        let db = Db::open_in_memory().unwrap();
        let text = setup_link(&db, "127.0.0.1:8080".parse().unwrap()).unwrap();
        assert!(text.contains("ssh -L 8080:127.0.0.1:8080 root@") && !text.contains("not encrypted"), "{text}");
        let code = text.split("http://localhost:8080/setup#").nth(1).unwrap().split_whitespace().next().unwrap();
        assert!(code.len() == 64 && db.setup_link_fits(&auth::sha256_hex(code)).unwrap());
        assert!(!db.setup_link_fits(code).unwrap(), "only the hash is stored");

        let text = setup_link(&db, "0.0.0.0:9000".parse().unwrap()).unwrap();
        assert!(!db.setup_link_fits(&auth::sha256_hex(code)).unwrap(), "a new link replaces the old one");
        let (ssh, open) = text.split_once("Without SSH").unwrap();
        assert!(ssh.contains("ssh -L 9000:127.0.0.1:9000") && ssh.contains("http://localhost:9000/setup#"), "{text}");
        assert!(open.contains(":9000/setup#") && open.contains("not encrypted"), "{text}");
        // An address of its own cannot be reached at 127.0.0.1, not even on the server.
        let text = setup_link(&db, "[fd00::5]:8080".parse().unwrap()).unwrap();
        assert!(text.contains("ssh -L 8080:[fd00::5]:8080") && text.contains("http://[fd00::5]:8080/setup#"), "{text}");

        db.create_user("admin", "h").unwrap();
        assert!(setup_link(&db, "127.0.0.1:8080".parse().unwrap()).unwrap_err().to_string().contains("set up already"));
    }
}
