# silt

See what is filling a developer's disk, and clear build output nobody is using.

Agents, worktrees and temporary checkouts each leave a build folder behind. `silt` shows where the space went, how
long each folder has been idle, and when the disk will be full. `silt clean` removes only the part that a build can
make again.

```
silt                    live view (q quits, r rescans)
silt report             last scan as text: the largest folders of each area, with full paths
silt scan               measure everything once
silt clean              list build output in idle folders; removes nothing (scans first if the last scan is over an hour old)
silt clean --delete     remove it, after checking each folder again
silt init               write a commented configuration file
```

![The live view: free space and its trend, a map of folders colored by idle time, and the biggest idle folders](docs/screenshot.png)

## Install

```
cargo install --git https://github.com/joshvera/silt
```

Then run `silt`. The first scan can take several minutes on a full disk. It works without a configuration file, but
only cleans `/tmp` until you add your own areas: run `silt init` and edit the file it writes.

Rust embeds the builder's home path in error locations. To build a binary to give to others, leave it out:

```
RUSTFLAGS="--remap-path-prefix=$HOME=/build" cargo build --release
```

It is developed and tested on macOS only. It needs `lsof`, `ps` and `git`, and a terminal with 24-bit color.

## What `clean` removes

A folder qualifies when all of these hold:

- its area is marked `clean = true` in the configuration
- no file inside was written for `idle_hours` (6 by default)
- no process has a file open in it, is running in it, or names it on its command line
- no file listed in `protect_mentions_in` mentions it

Inside such a folder, only build output goes, recognized by what its tool leaves behind and never by name alone:

| Kind | Recognized by |
|---|---|
| cargo | a `CACHEDIR.TAG` written by cargo, with a build next to it |
| lake | `.lake/build` next to a lakefile |
| node, next | `node_modules` or `.next` next to a `package.json` |
| swift | `out`, or a platform folder such as `arm64-apple-macosx`, in a `.build` next to a `Package.swift` |

A cleanup first renames what it removes to `.silt-removing-…`. If it is interrupted, a later one
usually removes the rest. Whatever still has that name can be deleted by hand. `silt clean --delete` scans again when
the last scan is over an hour old, so it can include folders that an earlier listing did not show.

These always stay:

- anything git tracks, or anything git cannot answer for
- build folders that hold a git repository, another volume, an excluded path, or a folder measured on its own
- folders where something could not be read
- folders whose path has characters outside plain ASCII, because `lsof` may print those differently

If open files, processes or a protected record cannot be read, nothing is removed.
Open files of other users' processes may not be visible without root.

## Configuration

`~/.config/silt/config.toml` defines the areas on the map and which of them may be cleaned. The built-in defaults
are in [`src/default.toml`](src/default.toml). History and the last scan are kept in `~/.cache/silt`.
`XDG_CONFIG_HOME` and `XDG_CACHE_HOME` replace `~/.config` and `~/.cache` when they are set.

The live view measures the folders again every hour, and `r` does it at once. To scan only while you are looking,
set `looked_at_command` to a command that knows, for example one that asks your terminal multiplexer whether the
pane is on screen. It runs with `sh -c` in the environment of `silt`, prints `yes` or `no`, and must exit
successfully. Write it at the top of the file, before the first `[section]`:

```toml
looked_at_command = 'test -e /tmp/watching && echo yes || echo no'
```

- While it says yes, folders are measured every 10 minutes at most. If the last scan is already older than that,
  the next one starts within about 10 seconds. A scan that took over 5 minutes rests twice as long as it took, up to
  an hour.
- While it says no, they are not measured.
- When it fails, answers something else, or takes over 5 seconds, they are measured hourly.

It runs every 10 seconds, but only once the last scan is at least 10 minutes old. It and what it started are ended
when it answers or runs out of time. If it can fail, make sure it fails rather than printing `no`. Only one window
measures, so the command is asked about that window and not about others.

Only the volume that holds the home folder is measured. macOS folders that need permission, such as Desktop and
Documents, are excluded by default.

## License

[MIT](LICENSE)
