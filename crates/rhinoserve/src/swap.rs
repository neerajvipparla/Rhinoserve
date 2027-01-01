//! A swap file for servers with little memory. Only ever adds one of its own, and only where there
//! is no swap at all.

use crate::sys::{Sys, ask, free_bytes, human, remove_if_there, say, write_file};
use anyhow::{Result, anyhow, bail};
use std::os::unix::fs::OpenOptionsExt;

pub const SWAP_FILE: &str = "/rhinoserve.swap";
const FSTAB: &str = "/etc/fstab";
const GB: u64 = 1 << 30;
/// Below this much memory a build can push the server into the out-of-memory killer.
const LITTLE_MEMORY: u64 = 3 * GB;
/// What has to stay free on the disk after adding the file.
const HEADROOM: u64 = 2 * GB;

/// `2G`, `512M` -> bytes.
pub fn parse_size(text: &str) -> Result<u64, String> {
    let (number, unit) = text.trim().split_at(text.trim().len().saturating_sub(1));
    let unit = match unit {
        "G" | "g" => GB,
        "M" | "m" => 1 << 20,
        _ => return Err("give a size such as 2G or 512M".into()),
    };
    match number.parse::<u64>().ok().and_then(|n| n.checked_mul(unit)) {
        Some(n) if (64 << 20..=64 * GB).contains(&n) => Ok(n),
        _ => Err("give a size between 64M and 64G, such as 2G".into()),
    }
}

/// (memory, swap) in bytes from `/proc/meminfo`.
fn memory(text: &str) -> Option<(u64, u64)> {
    let kb = |name: &str| text.lines().find_map(|l| l.strip_prefix(name)?.split_whitespace().next()?.parse::<u64>().ok());
    Some((kb("MemTotal:")? << 10, kb("SwapTotal:")? << 10))
}

/// Why a swap file cannot go on this kind of file system, if so.
fn unsupported(fs: &str) -> Option<String> {
    match fs {
        "ext2/ext3" | "ext4" | "xfs" => None,
        "btrfs" => Some("this disk uses btrfs, where a swap file needs special preparation. Run `btrfs filesystem mkswapfile --size 2g --uuid clear /swapfile`, then `swapon /swapfile`".into()),
        "zfs" => Some("this disk uses ZFS, which cannot hold a swap file safely. Add a swap partition instead".into()),
        other => Some(format!("a swap file is not known to work on this kind of disk ({other})")),
    }
}

/// The boot table. Bytes, because a comment in it can be in any encoding. Only a file that is not
/// there counts as empty: taking a failure for that would replace the whole table with our one line.
fn read_fstab(sys: &Sys) -> Result<Vec<u8>> {
    match std::fs::read(sys.path(FSTAB)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(anyhow!("{FSTAB} could not be read ({e}), so it was left alone")),
        result => Ok(result.unwrap_or_default()),
    }
}

fn is_ours(line: &[u8]) -> bool {
    line.split(u8::is_ascii_whitespace).find(|field| !field.is_empty()) == Some(SWAP_FILE.as_bytes())
}

/// The boot table with our line, or `None` if it is there already.
fn fstab_with(table: &[u8]) -> Option<Vec<u8>> {
    if table.split(|b| *b == b'\n').any(is_ours) {
        return None;
    }
    let newline = if table.is_empty() || table.ends_with(b"\n") { "" } else { "\n" };
    // nofail: a missing swap file must never stop the server from booting.
    Some([table, format!("{newline}{SWAP_FILE} none swap sw,nofail 0 0\n").as_bytes()].concat())
}

fn fstab_without(table: &[u8]) -> Vec<u8> {
    table.split_inclusive(|b| *b == b'\n').filter(|l| !is_ours(l)).flatten().copied().collect()
}

/// Add a swap file if the server needs one and the owner agrees. `wanted` is `--swap`; `refused`
/// is `--no-swap`. Only an explicit `--swap` that cannot be done is an error.
pub fn offer(sys: &Sys, wanted: Option<u64>, refused: bool, yes: bool) -> Result<()> {
    let Some((mem, swap)) = std::fs::read_to_string(sys.path("/proc/meminfo")).ok().and_then(|t| memory(&t)) else { return Ok(()) };
    if swap > 0 {
        if wanted.is_some() {
            say(format!("This server already has {} of swap; left as it is.", human(swap)));
        }
        return Ok(());
    }
    if refused || (wanted.is_none() && mem >= LITTLE_MEMORY) {
        return Ok(());
    }
    let size = wanted.unwrap_or(2 * GB);
    let obstacle = obstacle(sys, size)?;
    if let Some(why) = obstacle {
        if wanted.is_some() {
            bail!("cannot add swap: {why}");
        }
        say(format!("This server has {} of memory and no swap, so a build may run out of memory. No swap was added: {why}.", human(mem)));
        return Ok(());
    }
    if wanted.is_none() {
        say(format!("This server has {} of memory and no swap, so a build may run out of memory.", human(mem)));
        match if yes { Some(true) } else { ask(&format!("Add a {} swap file?", human(size)), true) } {
            Some(true) => {}
            Some(false) => return Ok(()),
            None => {
                say("No swap was added. To add some, run `rhinoserve install --swap 2G`.");
                return Ok(());
            }
        }
    }
    match add(sys, size) {
        Ok(()) => say(format!("Added {} of swap in {SWAP_FILE}, also after a restart ({FSTAB})", human(size))),
        // Some virtual servers do not allow swap at all. Not worth failing the installation for.
        Err(e) if wanted.is_none() => say(format!("Could not add swap, continuing without: {e:#}")),
        Err(e) => return Err(e),
    }
    Ok(())
}

fn obstacle(sys: &Sys, size: u64) -> Result<Option<String>> {
    if std::fs::symlink_metadata(sys.path(SWAP_FILE)).is_ok() {
        return Ok(Some(format!("{SWAP_FILE} already exists but is not in use. Turn it on with `swapon {SWAP_FILE}`, or delete it and run this again")));
    }
    let root = sys.path("/");
    if let Some(why) = unsupported(sys.run("stat", &["-f", "-c", "%T", &root.to_string_lossy()])?.trim()) {
        return Ok(Some(why));
    }
    let free = free_bytes(&root)?;
    Ok((free < size + HEADROOM).then(|| format!("the disk has {} free, and a {} swap file would leave too little", human(free), human(size))))
}

fn add(sys: &Sys, size: u64) -> Result<()> {
    let file = sys.path(SWAP_FILE);
    let path = file.to_string_lossy().into_owned();
    let table = read_fstab(sys)?;
    // Private from the start: swap holds whatever was in memory.
    std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&file)?;
    let result = (|| {
        sys.run("fallocate", &["-l", &size.to_string(), &path])?;
        sys.run("mkswap", &[&path])?;
        sys.run("swapon", &[&path])?;
        if let Some(table) = fstab_with(&table)
            && let Err(e) = write_file(&sys.path(FSTAB), &table, 0o644) {
                sys.ok("swapoff", &[&path]);
                return Err(e);
            }
        Ok(())
    })();
    if result.is_err() {
        let _ = remove_if_there(&file);
    }
    result
}

/// Uninstall: take away the swap file, if there is one of ours.
pub fn remove(sys: &Sys) -> Result<bool> {
    let file = sys.path(SWAP_FILE);
    let table = read_fstab(sys)?;
    if !file.exists() && fstab_with(&table).is_some() {
        return Ok(false);
    }
    let path = file.to_string_lossy();
    let in_use = std::fs::read_to_string(sys.path("/proc/swaps")).unwrap_or_default().lines().any(|l| l.split_whitespace().next() == Some(SWAP_FILE));
    if in_use {
        sys.run("swapoff", &[path.as_ref()]).map_err(|e| anyhow!("{SWAP_FILE} is still in use and was left as it is ({e:#})"))?;
    }
    if fstab_with(&table).is_none() {
        write_file(&sys.path(FSTAB), fstab_without(&table), 0o644)?;
    }
    remove_if_there(&file)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_need_a_unit_and_a_sensible_amount() {
        assert_eq!(parse_size("2G"), Ok(2 * GB));
        assert_eq!(parse_size("512m"), Ok(512 << 20));
        for bad in ["", "G", "2", "2T", "1M", "999G", "-1G", "99999999999999999999G", "1.5G"] {
            assert!(parse_size(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_boot_table_gets_one_line_and_loses_only_that_one() {
        // No newline at the end, and a comment that is not UTF-8.
        let original: &[u8] = b"# donn\xe9es\nUUID=1 / ext4 defaults 0 1\n/swapfile none swap sw 0 0";
        let with = fstab_with(original).unwrap();
        assert_eq!(with, [original, b"\n/rhinoserve.swap none swap sw,nofail 0 0\n"].concat());
        assert_eq!(fstab_with(&with), None, "never twice");
        assert_eq!(fstab_without(&with), [original, b"\n"].concat());
    }

    #[test]
    fn only_disks_known_to_hold_swap_files_are_used() {
        assert_eq!((unsupported("ext2/ext3"), unsupported("xfs")), (None, None));
        assert!(unsupported("btrfs").unwrap().contains("mkswapfile"));
        assert!(unsupported("zfs").unwrap().contains("partition"));
        assert!(unsupported("overlayfs").unwrap().contains("overlayfs"));
    }

    fn server(meminfo: &str) -> crate::testing::Server {
        let s = crate::testing::Server::new();
        s.write("/proc/meminfo", meminfo);
        s.write("/etc/fstab", "UUID=1 / ext4 defaults 0 1\n");
        s
    }

    #[test]
    fn swap_is_added_once_and_existing_swap_is_never_touched() {
        let s = server("MemTotal: 2000000 kB\nSwapTotal: 0 kB\n");
        offer(&s.sys, Some(64 << 20), false, false).unwrap();
        assert_eq!(s.calls("swapon").len(), 1);
        assert!(s.read("/etc/fstab").contains(SWAP_FILE));
        assert!(s.exists(SWAP_FILE));
        // It is in use now.
        s.write("/proc/meminfo", "MemTotal: 2000000 kB\nSwapTotal: 65536 kB\n");
        offer(&s.sys, Some(64 << 20), false, false).unwrap();
        assert_eq!(s.calls("swapon").len(), 1);

        s.write("/proc/swaps", &format!("Filename Type Size Used Priority\n{SWAP_FILE} file 65536 0 -2\n"));
        assert!(remove(&s.sys).unwrap());
        assert!(!s.exists(SWAP_FILE) && !s.read("/etc/fstab").contains(SWAP_FILE));
        assert_eq!(s.calls("swapoff").len(), 1);
        assert!(!remove(&s.sys).unwrap(), "nothing of ours is left");
    }

    #[test]
    fn a_boot_table_that_cannot_be_read_is_never_replaced() {
        let s = server("MemTotal: 2000000 kB\nSwapTotal: 0 kB\n");
        let table = b"# donn\xe9es\nUUID=1 / ext4 defaults 0 1\nUUID=2 /srv ext4 defaults 0 2\n";
        std::fs::write(s.path(FSTAB), table).unwrap();
        offer(&s.sys, Some(64 << 20), false, false).unwrap();
        assert_eq!(std::fs::read(s.path(FSTAB)).unwrap(), [table, &b"/rhinoserve.swap none swap sw,nofail 0 0\n"[..]].concat());
        assert!(remove(&s.sys).unwrap());
        assert_eq!(std::fs::read(s.path(FSTAB)).unwrap(), table);

        // Something reading really fails on.
        std::fs::remove_file(s.path(FSTAB)).unwrap();
        std::fs::create_dir(s.path(FSTAB)).unwrap();
        let err = offer(&s.sys, Some(64 << 20), false, false).unwrap_err().to_string();
        assert!(err.contains("/etc/fstab could not be read"), "{err}");
        assert!(!s.exists(SWAP_FILE) && remove(&s.sys).is_err());
    }

    #[test]
    fn nobody_to_ask_means_no_swap_and_a_failure_leaves_no_file() {
        let s = server("MemTotal: 2000000 kB\nSwapTotal: 0 kB\n");
        offer(&s.sys, None, true, true).unwrap();
        assert!(!s.exists(SWAP_FILE), "--no-swap");
        s.write("/fail/swapon", "");
        assert!(offer(&s.sys, Some(64 << 20), false, false).unwrap_err().to_string().contains("swapon"));
        assert!(!s.exists(SWAP_FILE) && !s.read("/etc/fstab").contains(SWAP_FILE));
        // A file of that name that is not ours to judge.
        s.write(SWAP_FILE, "x");
        assert!(offer(&s.sys, Some(64 << 20), false, false).unwrap_err().to_string().contains("already exists"));
        assert_eq!(s.read(SWAP_FILE), "x");
    }
}
