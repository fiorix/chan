//! The `wg` invocations the agent makes, against one interface:
//! `show IFACE dump`, `set IFACE peer KEY preshared-key (/dev/stdin|/dev/null) allowed-ips A,B`
//! and `set IFACE peer KEY remove`. Nothing else is ever passed to `wg`: not
//! the interface's private key, listen port or fwmark, no other interface
//! name, and never a preshared key in `argv`.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use anyhow::{bail, Context};

/// The peer operations the reconciler needs; a trait so the rule is tested
/// against a recording fake.
pub trait Wg {
    /// The public keys of the interface's peers.
    fn peer_keys(&self) -> anyhow::Result<BTreeSet<String>>;
    /// Create `key` or replace its preshared key and allowed IPs.
    fn set_peer(
        &self,
        key: &str,
        allowed_ips: &[String],
        preshared_key: Option<&str>,
    ) -> anyhow::Result<()>;
    /// Remove the peer `key`.
    fn remove_peer(&self, key: &str) -> anyhow::Result<()>;
}

/// `wg` from wireguard-tools, run with the interface name as its only
/// device argument.
#[derive(Debug, Clone)]
pub struct WgCommand {
    bin: PathBuf,
    interface: String,
}

impl WgCommand {
    pub fn new(bin: PathBuf, interface: String) -> Self {
        Self { bin, interface }
    }

    fn run(&self, args: &[&str], stdin_line: Option<&str>) -> anyhow::Result<Output> {
        let mut command = Command::new(&self.bin);
        command
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if stdin_line.is_some() {
            command.stdin(Stdio::piped());
        } else {
            command.stdin(Stdio::null());
        }
        let mut child = command
            .spawn()
            .with_context(|| format!("running {}", self.bin.display()))?;
        if let Some(secret) = stdin_line {
            let mut stdin = child
                .stdin
                .take()
                .context("opening wg stdin pipe for preshared-key")?;
            // Ignore BrokenPipe here if wg already exited early; wait_with_output
            // below surfaces wg's non-zero status and stderr.
            if let Err(err) = stdin
                .write_all(secret.as_bytes())
                .and_then(|()| stdin.write_all(b"\n"))
            {
                if err.kind() != std::io::ErrorKind::BrokenPipe {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(err).context("writing preshared-key to wg stdin");
                }
            }
        }
        let output = child
            .wait_with_output()
            .with_context(|| format!("waiting for {}", self.bin.display()))?;
        if !output.status.success() {
            // stderr only: stdout of `show dump` carries the private key and PSKs.
            bail!(
                "{} {} exited with {}: {}",
                self.bin.display(),
                args[..args.len().min(4)].join(" "),
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(output)
    }
}

impl Wg for WgCommand {
    fn peer_keys(&self) -> anyhow::Result<BTreeSet<String>> {
        let output = self.run(&["show", &self.interface, "dump"], None)?;
        let dump = String::from_utf8(output.stdout)
            .context("wg show dump printed output that is not UTF-8")?;
        Ok(parse_dump_keys(&dump))
    }

    fn set_peer(
        &self,
        key: &str,
        allowed_ips: &[String],
        preshared_key: Option<&str>,
    ) -> anyhow::Result<()> {
        let ips = allowed_ips.join(",");
        let psk_source = if preshared_key.is_some() {
            "/dev/stdin"
        } else {
            "/dev/null"
        };
        self.run(
            &[
                "set",
                &self.interface,
                "peer",
                key,
                "preshared-key",
                psk_source,
                "allowed-ips",
                &ips,
            ],
            preshared_key,
        )
        .map(drop)
    }

    fn remove_peer(&self, key: &str) -> anyhow::Result<()> {
        self.run(&["set", &self.interface, "peer", key, "remove"], None)
            .map(drop)
    }
}

/// The peer public keys of `wg show IFACE dump`. The first line is the
/// interface itself (private key, public key, listen port, fwmark) and is
/// skipped without being kept; every further line is one peer whose first
/// tab-separated field is its public key (field 2 is its preshared key, also
/// skipped and never kept).
pub fn parse_dump_keys(dump: &str) -> BTreeSet<String> {
    dump.lines()
        .skip(1)
        .filter_map(|line| {
            let mut fields = line.split('\t');
            let key = fields.next()?;
            // A peer line has eight fields; anything shorter is not one.
            (fields.count() >= 7 && !key.is_empty()).then(|| key.to_string())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::peers::tests::key;

    #[test]
    fn the_dump_yields_peer_keys_and_never_the_interface_or_preshared_key() {
        let dump = format!(
            "{private}\t{public}\t51820\toff\n\
             {a}\t{psk}\t(none)\t10.7.0.2/32\t0\t0\t0\toff\n\
             {b}\t(none)\t203.0.113.9:4500\t10.7.0.3/32,fd00:7::3/128\t1730000000\t10\t20\t25\n",
            private = key(9),
            public = key(8),
            psk = key(77),
            a = key(1),
            b = key(2),
        );
        let keys = parse_dump_keys(&dump);
        assert_eq!(keys, BTreeSet::from([key(1), key(2)]));
        assert!(!keys.contains(&key(9)));
        assert!(!keys.contains(&key(77)));
        assert!(parse_dump_keys("").is_empty());
        assert!(parse_dump_keys(&format!("{}\t{}\t51820\toff\n", key(9), key(8))).is_empty());
    }
}
