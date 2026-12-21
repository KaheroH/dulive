# dulive

A live disk-usage tree for the terminal. Point it at a directory and it shows a
`tree`-style view with sizes, Nerd Font file-type icons and an event log underneath.
Rows flash green when something grows or appears, red when it shrinks or goes away,
and blue when it moves.

```
dulive [PATH]                  # defaults to .
dulive /                       # whole system, minus other mounts and /nix/store
dulive / --include-nix-store   # the store too (millions of files, see Limits)
dulive --exclude ~/.cache ~    # skip a subtree, repeatable
dulive --icons none            # no Nerd Font? folders get ▸/▾ instead
DULIVE_LOG=debug dulive ~/projects
```

Keys are Colemak first: `n`/`e` move down and up, `h`/`i` fold and unfold (arrows and
`j`/`k`/`l` work too), `g`/`G` jump to the top or bottom, `s` switches between size
and name order, `tab` hides the log, `c` clears it, `t` opens the flow view, and `q` or
`ctrl+c` quits.

The flow view ([flowmap](https://github.com/KaheroH/flowmap)) is dulive's own telemetry as a
topology: event loop, app state, size tree, and the kernel (inotify, filesystem) they call,
with rates and warn/error counts per component, each component's logs, and Enter to open a
record's whole trace. Each key press, watcher batch and scan carries its own `trace_id`.
`t`, `Esc` or `q` closes it.

## How it works

Directories are watched one at a time as the scan reaches them, each one watched
just before it's read, so nothing created in between is missed. The scan runs in 40 ms
slices and can pause partway through a single directory, so the tree fills in live
and the keys keep working even while `/` is being read. Watcher events wait until the
scan finishes, so a half-read tree never produces bogus "created" lines.

After that, every event re-stats only the paths involved, and each directory's total
is updated by walking up its ancestors. A write deep in the tree costs O(depth), not a
rescan. Renames arrive from `notify` as `From`/`To`/`Both` triples. A `From` that
never gets paired within 100 ms means the entry left the tree, and it counts as a
delete. If the kernel's event queue overflows, dulive rescans from scratch.

The tree is an arena of nodes, each storing only its own name, parent and size. A hash
table of node IDs keyed by (parent, name) handles path lookups. That comes to about
137 bytes per entry, measured on a 9M-entry `/nix/store`.

Sizes are apparent sizes (`st_size`), not allocated blocks, and symlinks are never
followed.

## Defaults that skip things

- **Other filesystems.** Mount points are skipped, the same as `du -x`, which keeps
  `/proc`, `/sys` and WSL's `/mnt/c` out of a scan of `/`. `--cross-filesystems`
  includes them.
- **`/nix/store`.** Skipped whenever it sits under the root (7.6M files in 1.4M
  directories on a typical machine, nearly three times the default inotify watch
  limit). `--include-nix-store` scans it anyway.
- **dulive's own log directory.** Always skipped, because otherwise every log line
  would be a change that causes the next log line.

The header shows how many paths were skipped, which directories couldn't be read, and
how many directories aren't live because their watch couldn't be added.

## Limits

- Linux only, and only on filesystems with working inotify. `/mnt/c` under WSL is
  not one of them.
- One inotify watch per directory, so very large trees can hit
  `fs.inotify.max_user_watches`. Raise it with
  `boot.kernel.sysctl."fs.inotify.max_user_watches"` on NixOS. Past the limit, the
  remaining directories are scanned once and counted as "not live".
- `notify` keeps roughly 1 KB of bookkeeping per watched directory on top of the
  tree. A scan of `/` without the store (150k directories, 770k files) takes about
  340 MB.
- Hard links are counted once per path.

## Logs

Logs go to `$XDG_STATE_HOME/dulive/dulive.YYYY-MM-DD.log` (seven days kept), or to
`--log-dir`. Each fs batch and each key press carries its own ID under the session
span. Set `DULIVE_LOG=debug` to see each reconcile and why it was classified the
way it was.

Measure memory per entry on any big tree with:

```
DULIVE_MEM_ROOT=/nix/store cargo test --release mem -- --ignored --nocapture
```
