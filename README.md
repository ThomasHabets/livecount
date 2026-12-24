# livecount

Livecount is a widget for web pages showing how many browsers are
currently open to this exact page.

## Building

Normally: `cargo build --release`.

Completely static: `cargo build --target x86_64-unknown-linux-musl --release`

## Development checks and releases

Install `tickbox` and `cargo-deny` with `cargo install --locked tickbox cargo-deny`.
Install the Git hook with `ln -s ../../extra/pre-commit .git/hooks/pre-commit`
(the hook also uses `schedtool`). It runs checks against the staged changes.
To check the working tree directly, run
`NODIFF=true tickbox --dir tickbox/pre-commit`.

GitHub Actions runs the same checks for pushes and pull requests to `main`.
Run the Release workflow manually on `main` after CI passes. Leave the version
blank to bump the patch version, or supply a newer `MAJOR.MINOR.PATCH` version.
The workflow updates Cargo.toml and Cargo.lock, builds and tests the release,
pushes the version commit and tag, and creates a GitHub release with a Linux
x86-64 binary archive. The repository must allow Actions to push to `main`.

## Listening

There are two modes to run in.

### Mode 1: Listen for plain HTTP on a TCP port

`livecount --listen '[::1]:8000'`

TLS is terminated by sni-router. Livecount no longer accepts `--cert` or `--key`.

### Mode 2: Listen on a unix datagram socket for fd passing

This is for use with [sni-router from
tarweb](https://github.com/ThomasHabets/tarweb).

Socket handoff mode listens on a Unix datagram socket and expects each datagram
to include one `SCM_RIGHTS` file descriptor plus the initial plain HTTP bytes to
prepend to reads from that descriptor:

`livecount --unix-listen /run/livecount.sock --unix-listen-group www-data --unix-listen-mode 660`

`--unix-listen-mode` is parsed as octal, matching normal `chmod` input.

When `--unix-listen-mode` is given, the socket is created with no permissions,
and is only opened up to the requested mode after the group has been set, so
it is never accessible to anyone else in between. Without it the socket gets
the umask default.

Keep the socket in a directory that only trusted users can write to. Anyone who
can write to the directory can replace the socket and receive the handoffs.

## Count updates

`--max-updates-per-second N` sets a sustained budget per page across all
subscribers (default 1,000). Set N to 0 to send every change immediately.
New subscribers always get their first count immediately. Initial counts
and WebSocket control frames are exempt.

Each page can spend up to one second of credit on immediate updates.
When credit runs low, livecount combines changes and sends the latest
count once enough credit returns, even if no further changes occur.
A broadcast larger than the budget goes out together and uses future
credit. For example, at 1,000 updates per second, a busy page with 5,000
recipients can broadcast roughly once every five seconds. Idle pages
send no periodic counts. Prometheus gauges update immediately.

## URLs

### /livecount/health

Test page. Not really a health page.

### /livecount/metrics

Prometheus metrics. Use `--max-pages N` to track up to N active pages individually
(default 10,000). Set N to 0 for unlimited tracking.
Additional pages share one extra `page_active{page="overflow"}` series
that counts their active sessions.

Overflow clients receive `0` once and no further count updates. They stay
in overflow until disconnecting. When a tracked page loses its last client,
the next new page can use the free slot.

## TODO

* Clean up all the logic. This was literally my first Rust program, so it's a
  bit shit.
