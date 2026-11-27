# Building Debian Package

To build a .deb package with version specified in `Cargo.toml`
execute:

```
make
```

Optionally, version can be specified as environment variable:

```
make VERSION=0.1.2
```

Remember to update `changelog` when building a new version.

The script updates version number in `Cargo.toml` (so that executing
the app with `--version` option prints the correct value) and
therefore it may leave the repository in a dirty state (if version
different from the one in `Cargo.toml` was specified as environment
variable). Also, Makefile uses `lintian` tool to lint the resulting
package - install it with

```
apt install lintian
```

## When the password should not go in `/etc/default`

The unit reads `/etc/default/syno-photo-frame`, which is where the share link, the options and the
passwords live. That is the right shape for a package: one file to edit, and `dpkg` leaves your
edits alone on upgrade.

It is not always the right shape for a machine. A password has to survive being written into a
`KEY=value` file and read back out, and the characters passwords are made of are the characters
that break such files. This project has already lost an evening to it: a password containing a
double quote left a *shell*-sourced file unterminated, the variable was never set, and the frame
reported `530 Login incorrect` as though the credential were wrong. systemd's `EnvironmentFile`
has its own quoting rules rather than the shell's, but it is the same class of risk, and a frame
that will not log in looks identical whatever the cause.

Where the password already lives in a file of its own, point `ExecStart` at a small script that
reads it and leaves the rest of the unit alone:

```ini
ExecStart=/home/pi/start.sh
WorkingDirectory=/home/pi
```

The script reads the secret as a value rather than as syntax, which is the whole point:

```sh
IFS= read -r secret < "$file" || true   # `read` reports failure at a file with no trailing
[ -n "$secret" ] || return 1            # newline, so test the value, not the exit status
```

Have the script send its output to the journal when systemd started it, or `journalctl -u` will
have nothing to show:

```sh
if [ -n "${INVOCATION_ID:-}" ]; then    # set by systemd for every service it starts
    exec ./syno-photo-frame "${args[@]}"
else
    exec ./syno-photo-frame "${args[@]}" >> "$logfile" 2>&1
fi
```

Everything else in the unit -- `Restart=on-failure`, the supplementary groups, the deliberate
absence of `WatchdogSec` -- is unchanged and is the part worth having either way.
