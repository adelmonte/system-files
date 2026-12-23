# system-files

Two small programs that give a Linux system the files, folders, users and
groups it needs, from the lists packages ship:

- `etmpfiles` reads `tmpfiles.d`: makes missing folders and files, sets their
  owners and modes, and deletes temporary files that haven't been used lately.
- `esysusers` reads `sysusers.d`: adds system users and groups.

They read the same lists as systemd-tmpfiles and systemd-sysusers and take the
same options, without needing systemd or its source.

## Use

    etmpfiles --create --remove --boot    # while booting
    etmpfiles --create                    # after installing something
    etmpfiles --clean                     # every day or so
    esysusers                             # while booting, before etmpfiles

Add `--dry-run` to see what would happen. `etmpfiles --help`, and the manual
pages `tmpfiles.d(5)` and `sysusers.d(5)`, have the rest.

Your own lists go in `/etc/tmpfiles.d` and `/etc/sysusers.d`. One with the same
name as a packaged list replaces it, and a link to `/dev/null` turns it off.

## Safety

`etmpfiles` runs as root in folders anyone can write to. It opens every path
one folder at a time and holds on to what it opened. It never goes from
something one user owns to something another user owns, so a link planted in
`/tmp` can't lead it to `/etc`. Files get their name only once they're
complete.

`esysusers` only adds. Existing users and groups, and lines it doesn't know,
stay as they are. It writes all the account files out in full before it
replaces the first, takes the same lock as `useradd` and `passwd`, and keeps
the last version as `/etc/passwd-` and so on.

## Not the same as systemd's

- `a`, `A`, `t` and `T` lines (access lists, extended attributes) aren't
  supported. They're reported and skipped.
- `v`, `q` and `Q` make plain folders, not Btrfs subvolumes.
- `w` replaces what's in a file. systemd writes over the start of it and leaves
  the rest.
- `--user`, `--purge`, `--image` and `--replace` don't exist, and `$` does
  nothing.
- A line that can't do its work because something else is in its place makes
  the program fail (exit code 73).

## Install from source

    cargo build --release
    sudo install -Dm755 target/release/{etmpfiles,esysusers} -t /usr/bin
    sudo install -Dm644 tmpfiles.d/*.conf -t /usr/lib/tmpfiles.d
    sudo install -Dm644 sysusers.d/*.conf -t /usr/lib/sysusers.d
    sudo install -Dm644 factory/*.conf -t /usr/share/factory/etc

`tests/compare.sh /path/to/systemd-tmpfiles` runs both programs on thousands of
random folders in a sandbox and shows where the results differ. It needs root
and bubblewrap.

## License

GPL-3.0-or-later
